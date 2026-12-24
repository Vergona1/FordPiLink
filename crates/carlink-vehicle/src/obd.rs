//! ELM327 OBD-II adapter on a serial port (USB-A adapter, usually `/dev/ttyUSB0`).
//!
//! Layers:
//! * [`PidTable`]: the data-driven list of requests (`src/data/obd_pids.toml`),
//!   each with a service, PID or DID, byte count, linear scale and the sample
//!   it feeds. Pure data; validated by [`PidTable::validate`].
//! * [`decode`], [`parse_response`], [`parse_supported`], [`sample_for`]: pure
//!   functions from bytes to values.
//! * [`Elm`]: the ELM327 text protocol over any `AsyncRead + AsyncWrite`
//!   (prompt `>` terminated replies, echo and framing noise tolerated).
//! * [`ObdSource`]: the [`VehicleDataSource`]: opens the serial port, runs the
//!   init script, probes supported PIDs, asks the adapter which protocol it
//!   found, polls on two intervals, polls less once the engine has been off for
//!   about a minute ([`EngineWatch`]: RPM every 2 s, slow PIDs every
//!   `engine_off_interval_ms`), and reconnects with a back-off.
//!
//! Custom request headers (`header` of a table entry, for mode 0x22) are only
//! used on CAN protocols (`ATDPN` 6..=9), where the functional header that
//! mode 01 needs afterwards is known: `7DF` on 11-bit and `18DB33F1` on 29-bit
//! identifiers. On any other protocol such entries are skipped.
//!
//! Unexpected replies never panic: a reply that does not decode is skipped and
//! logged at debug level; a transport error or a fatal adapter message ends the
//! session and the source reconnects.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use carlink_core::config::ObdConfig;
use carlink_core::services::VehicleDataSource;
use carlink_core::shutdown::Shutdown;
use carlink_core::vehicle::{DataSource, VehicleReading, VehicleSample};
use carlink_core::{ServiceError, ServiceResult};
use serde::Deserialize;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc;
use tokio::time::{Instant, sleep_until, timeout};
use tokio_serial::SerialPortBuilderExt;
use tracing::{debug, info, warn};

use crate::VehicleError;

const BUILTIN_TABLE: &str = include_str!("data/obd_pids.toml");
/// Largest reply accepted before the prompt; anything bigger is noise.
const MAX_REPLY_BYTES: usize = 4096;
/// Wait after a failed session before reopening the port.
const RECONNECT_BACKOFF: Duration = Duration::from_secs(5);
/// Longest wait between attempts while no session gets the adapter ready
/// (adapter unplugged, or ignition off: `UNABLE TO CONNECT`). Kept short so
/// data appears soon after the engine starts.
const MAX_RECONNECT_BACKOFF: Duration = Duration::from_secs(15);
/// Consecutive replies for other PIDs after which the session restarts.
const MAX_MISALIGNED: u32 = 5;
/// Continuous time of zero or missing RPM after which the engine counts as
/// off, ms. Longer than an auto start-stop halt at a light.
const ENGINE_OFF_AFTER_MS: u64 = 60_000;
/// Fewest consecutive zero or missing RPM readings for "engine off".
const MIN_ENGINE_OFF_POLLS: u32 = 3;
/// Interval at which RPM is probed while the engine is off.
const ENGINE_OFF_PROBE: Duration = Duration::from_secs(2);
/// Longest time a fuel level is repeated between two engine-off polls.
const FUEL_HOLD: Duration = Duration::from_secs(60);
/// Longest wait for the protocol search (`0100` after `ATSP`).
const PROTOCOL_SEARCH_WAIT: Duration = Duration::from_secs(12);
/// Functional broadcast request header on 11-bit CAN (ELM protocols 6 and 8).
const FUNCTIONAL_HEADER_11BIT: &str = "7DF";
/// Functional broadcast request header on 29-bit CAN (ELM protocols 7 and 9).
const FUNCTIONAL_HEADER_29BIT: &str = "18DB33F1";
/// Set once the refusal of custom-header PIDs has been logged at warn level.
static HEADER_REFUSAL_LOGGED: AtomicBool = AtomicBool::new(false);

/// Consecutive zero or missing RPM readings, taken every `fast_interval_ms`,
/// that span one minute (`ENGINE_OFF_AFTER_MS`).
pub fn engine_off_polls(fast_interval_ms: u64) -> u32 {
    let polls = ENGINE_OFF_AFTER_MS / fast_interval_ms.max(1);
    u32::try_from(polls)
        .unwrap_or(u32::MAX)
        .max(MIN_ENGINE_OFF_POLLS)
}

/// Engine state from the RPM readings. The engine counts as off only after
/// `off_after` consecutive readings of zero or no data, so an auto start-stop
/// halt does not pause the polling; one positive reading means running again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EngineWatch {
    off_after: u32,
    misses: u32,
    running: bool,
}

impl EngineWatch {
    /// A watch that starts in the running state.
    pub fn new(off_after: u32) -> Self {
        Self {
            off_after: off_after.max(1),
            misses: 0,
            running: true,
        }
    }

    /// Whether the engine counts as running.
    pub fn running(&self) -> bool {
        self.running
    }

    /// Takes one RPM reading (`None`: no data). Returns the new state when it
    /// changed.
    pub fn observe(&mut self, rpm: Option<f64>) -> Option<bool> {
        let before = self.running;
        if rpm.is_some_and(|rpm| rpm > 0.0) {
            self.misses = 0;
            self.running = true;
        } else {
            self.misses = self.misses.saturating_add(1);
            if self.misses >= self.off_after {
                self.running = false;
            }
        }
        (self.running != before).then_some(self.running)
    }
}

/// The protocol number in an `ATDPN` reply: one hex digit, with a leading `A`
/// when the protocol was found automatically (`A6`, `6`, `A`, `AA`).
pub fn parse_protocol_number(lines: &[String]) -> Option<u8> {
    lines.iter().find_map(|line| {
        let text = compact(line);
        let digit = match text.as_bytes() {
            [d] => *d,
            [b'A', d] => *d,
            _ => return None,
        };
        char::from(digit)
            .to_digit(16)
            .and_then(|n| u8::try_from(n).ok())
    })
}

/// The functional request header of an ELM protocol number, for the CAN
/// protocols where it is known.
pub fn functional_header_for(protocol: u8) -> Option<&'static str> {
    match protocol {
        6 | 8 => Some(FUNCTIONAL_HEADER_11BIT),
        7 | 9 => Some(FUNCTIONAL_HEADER_29BIT),
        _ => None,
    }
}

/// Poll group of a PID.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Group {
    /// Polled at `vehicle.obd.fast_interval_ms`.
    Fast,
    /// Polled at `vehicle.obd.slow_interval_ms`.
    Slow,
}

/// One request/response pair of the PID table.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct PidDef {
    /// Human name, used in logs.
    pub name: String,
    /// Service byte: 1 or 0x22.
    pub mode: u8,
    /// PID (mode 1, one byte) or DID (mode 0x22, two bytes).
    pub pid: u16,
    /// Number of leading data bytes that form the raw integer (1..=4).
    pub bytes: u8,
    /// Multiplier applied to the raw integer.
    pub scale: f64,
    /// Added after scaling.
    #[serde(default)]
    pub offset: f64,
    /// Which [`VehicleSample`] the value becomes; see [`sample_for`].
    pub sample: String,
    /// Poll group.
    pub group: Group,
    /// CAN request header for `ATSH`; `None` uses the functional header.
    #[serde(default)]
    pub header: Option<String>,
    /// Provenance and caveats.
    #[serde(default)]
    pub note: String,
}

/// The PID table.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct PidTable {
    /// The `[[pid]]` entries.
    #[serde(rename = "pid", default)]
    pub pids: Vec<PidDef>,
}

impl PidTable {
    /// The table shipped inside the crate.
    pub fn builtin() -> Result<Self, VehicleError> {
        Self::from_toml(BUILTIN_TABLE)
    }

    /// Parses and validates a table.
    pub fn from_toml(text: &str) -> Result<Self, VehicleError> {
        let table: Self = toml::from_str(text)
            .map_err(|e| VehicleError::Config(format!("OBD PID table: {e}")))?;
        table.validate()?;
        Ok(table)
    }

    /// Adds raw mode 01 polls for `vehicle.obd.extra_pids` that the table does
    /// not already cover. Each publishes its first data byte as
    /// `extra:obd_pid_<hex>_raw`, which is how an unknown PID is first logged.
    pub fn with_extra_pids(mut self, extra: &[u8]) -> Self {
        for &pid in extra {
            if self
                .pids
                .iter()
                .any(|d| d.mode == 1 && d.pid == u16::from(pid))
            {
                continue;
            }
            self.pids.push(PidDef {
                name: format!("extra_pid_{pid:02x}"),
                mode: 1,
                pid: u16::from(pid),
                bytes: 1,
                scale: 1.0,
                offset: 0.0,
                sample: format!("extra:obd_pid_{pid:02x}_raw"),
                group: Group::Slow,
                header: None,
                note: "configured extra PID, raw first byte".into(),
            });
        }
        self
    }

    /// Checks every entry; returns the first problem.
    pub fn validate(&self) -> Result<(), VehicleError> {
        for def in &self.pids {
            let fail = |why: &str| VehicleError::Config(format!("OBD PID '{}': {why}", def.name));
            match def.mode {
                0x01 if def.pid > 0xFF => return Err(fail("mode 01 PIDs are one byte")),
                0x01 | 0x22 => {}
                _ => return Err(fail("mode must be 0x01 or 0x22")),
            }
            if !(1..=4).contains(&def.bytes) {
                return Err(fail("bytes must be 1..=4"));
            }
            if !def.scale.is_finite() || !def.offset.is_finite() {
                return Err(fail("scale and offset must be finite"));
            }
            if sample_for(&def.sample, 0.0).is_none() {
                return Err(fail(&format!("unknown sample '{}'", def.sample)));
            }
            if let Some(h) = &def.header
                && (!(h.len() == 3 || h.len() == 8) || !h.bytes().all(|b| b.is_ascii_hexdigit()))
            {
                return Err(fail("header must be a 3- or 8-digit hex CAN id"));
            }
        }
        Ok(())
    }
}

/// The ELM request for a PID, e.g. `010C` or `22F190`.
pub fn request(def: &PidDef) -> String {
    if def.mode == 0x01 {
        format!("{:02X}{:02X}", def.mode, def.pid as u8)
    } else {
        format!("{:02X}{:04X}", def.mode, def.pid)
    }
}

/// The reply prefix that identifies a PID, e.g. `410C` or `62F190`.
pub fn reply_prefix(def: &PidDef) -> String {
    let service = def.mode.wrapping_add(0x40);
    if def.mode == 0x01 {
        format!("{service:02X}{:02X}", def.pid as u8)
    } else {
        format!("{service:02X}{:04X}", def.pid)
    }
}

/// Decodes the first `bytes` data bytes: `raw * scale + offset`.
pub fn decode(def: &PidDef, data: &[u8]) -> Option<f64> {
    let raw_bytes = data.get(..usize::from(def.bytes))?;
    let raw = raw_bytes
        .iter()
        .fold(0u64, |acc, b| (acc << 8) | u64::from(*b));
    let value = raw as f64 * def.scale + def.offset;
    value.is_finite().then_some(value)
}

/// Data bytes of the reply to `def`, or `None` when the reply is for another
/// PID or carries no data (`NO DATA`, `?`).
pub fn parse_response(def: &PidDef, lines: &[String]) -> Option<Vec<u8>> {
    let prefix = reply_prefix(def);
    find_all_data(lines, &prefix)
        .into_iter()
        .find(|data| decode(def, data).is_some())
}

/// Compact upper-case text of one reply line: spaces removed.
fn compact(line: &str) -> String {
    line.chars()
        .filter(|c| !c.is_whitespace())
        .collect::<String>()
        .to_ascii_uppercase()
}

/// Frames of a reply with the ISO-TP framing removed: a leading `N:` frame index
/// is stripped, and a bare three-digit length line is dropped. Each item is the
/// frame text and whether it carried an index (continuation frames always do).
fn frames(lines: &[String]) -> Vec<(String, bool)> {
    let mut out = Vec::with_capacity(lines.len());
    for line in lines {
        let text = compact(line);
        let indexed_rest = text
            .split_once(':')
            .filter(|(index, _)| {
                (1..=2).contains(&index.len()) && index.bytes().all(|b| b.is_ascii_hexdigit())
            })
            .map(|(_, rest)| rest.to_string());
        let (body, indexed) = match indexed_rest {
            Some(rest) => (rest, true),
            None => (text, false),
        };
        // a length line of a multi-frame reply, e.g. "014"
        if body.len() == 3 && body.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        if !body.is_empty() {
            out.push((body, indexed));
        }
    }
    out
}

/// Finds the first reply whose data starts with `prefix` (spaces ignored) and
/// returns the hex bytes after it, joining the continuation frames of a multi-frame
/// reply.
pub fn find_data(lines: &[String], prefix: &str) -> Option<Vec<u8>> {
    find_all_data(lines, prefix).into_iter().next()
}

/// Data of every reply whose text starts with `prefix`, one entry per ECU reply
/// line. Each entry includes the continuation frames that follow it.
pub fn find_all_data(lines: &[String], prefix: &str) -> Vec<Vec<u8>> {
    let frames = frames(lines);
    let mut out = Vec::new();
    for (i, (text, _)) in frames.iter().enumerate() {
        let Some(rest) = text.strip_prefix(prefix) else {
            continue;
        };
        let mut joined = rest.to_string();
        for (next, indexed) in &frames[i + 1..] {
            if !*indexed {
                break;
            }
            joined.push_str(next);
        }
        if let Some(bytes) = parse_hex(&joined) {
            out.push(bytes);
        }
    }
    out
}

/// Even-length hex text to bytes.
pub fn parse_hex(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) || !text.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    text.as_bytes()
        .chunks(2)
        .map(|pair| {
            let s = std::str::from_utf8(pair).ok()?;
            u8::from_str_radix(s, 16).ok()
        })
        .collect()
}

/// PIDs a bitmap reply (`41 00`, `41 20`, ...) declares as supported. `base` is
/// the PID of the bitmap itself; bit 0 (MSB of the first byte) is `base + 1`.
pub fn parse_supported(base: u8, data: &[u8]) -> Vec<u8> {
    let Some(bytes) = data.get(..4) else {
        return Vec::new();
    };
    let bits = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    (0..32u32)
        .filter(|i| bits & (1 << (31 - i)) != 0)
        .filter_map(|i| base.checked_add(i as u8 + 1))
        .collect()
}

/// Maps a sample name and a decoded value to a [`VehicleSample`].
///
/// Names are the `sample` column of the PID table. `speed_kmh` is converted to
/// m/s; `extra:<name>` becomes [`VehicleSample::Extra`].
pub fn sample_for(name: &str, value: f64) -> Option<VehicleSample> {
    let v = value as f32;
    Some(match name {
        "engine_rpm" => VehicleSample::EngineRpm(v),
        "speed_kmh" => VehicleSample::SpeedMps((value / 3.6) as f32),
        "fuel_level_pct" => VehicleSample::FuelLevelPct(v),
        "coolant_temp_c" => VehicleSample::CoolantTempC(v),
        "outside_temp_c" => VehicleSample::OutsideTempC(v),
        "intake_temp_c" => VehicleSample::IntakeTempC(v),
        "battery_volts" => VehicleSample::BatteryVolts(v),
        "fuel_rate_lph" => VehicleSample::FuelRateLph(v),
        "odometer_km" => VehicleSample::OdometerKm(value),
        "barometric_kpa" => VehicleSample::BarometricKpa(v),
        "engine_load_pct" => VehicleSample::EngineLoadPct(v),
        "throttle_pct" => VehicleSample::ThrottlePct(v),
        other => {
            let name = other.strip_prefix("extra:")?;
            if name.is_empty() || name.len() > 64 {
                return None;
            }
            VehicleSample::Extra {
                name: name.to_string(),
                value,
            }
        }
    })
}

/// Errors in an ELM reply that end the session.
fn check_fatal(lines: &[String]) -> Result<(), VehicleError> {
    for line in lines {
        let upper = line.to_ascii_uppercase();
        let fatal = upper.contains("UNABLE TO CONNECT")
            || (upper.contains("BUS INIT") && upper.contains("ERROR"))
            || upper.contains("CAN ERROR")
            || upper.contains("BUS ERROR")
            || upper.starts_with("ERR");
        if fatal {
            return Err(VehicleError::Obd(format!("adapter reported '{line}'")));
        }
    }
    Ok(())
}

/// Progress text of the adapter that is not part of a reply. A failed
/// `BUS INIT: ...ERROR` is kept, for [`check_fatal`].
fn is_progress(line: &str) -> bool {
    let upper = line.to_ascii_uppercase();
    upper == "SEARCHING..." || (upper.starts_with("BUS INIT") && !upper.contains("ERROR"))
}

/// Splits the raw reply text into trimmed, non-empty lines, without the progress
/// messages (`SEARCHING...`, `BUS INIT: OK`).
pub fn parse_lines(raw: &[u8]) -> Vec<String> {
    String::from_utf8_lossy(raw)
        .split(['\r', '\n'])
        .map(str::trim)
        .filter(|l| !l.is_empty() && !is_progress(l))
        .map(str::to_string)
        .collect()
}

/// The ELM327 text protocol over any duplex byte stream.
#[derive(Debug)]
pub struct Elm<T> {
    io: T,
    rx: Vec<u8>,
    timeout: Duration,
    trace: bool,
    /// The custom CAN header currently set with `ATSH`; `None` means the
    /// functional header is in effect (the adapter default, or restored).
    header: Option<String>,
    /// The functional header of the protocol in use, once [`Elm::detect_protocol`]
    /// found a CAN protocol. `None` refuses custom headers.
    functional_header: Option<&'static str>,
    /// The last reply had ECU lines for another PID and none for the request.
    misaligned: bool,
}

impl<T: AsyncRead + AsyncWrite + Unpin> Elm<T> {
    /// Wraps a stream. `timeout` is the normal reply wait; `trace` logs every
    /// exchange at info level.
    pub fn new(io: T, timeout: Duration, trace: bool) -> Self {
        Self {
            io,
            rx: Vec::with_capacity(256),
            timeout,
            trace,
            header: None,
            functional_header: None,
            misaligned: false,
        }
    }

    /// Asks the adapter which protocol is in use (`ATDPN`) and remembers the
    /// functional header that goes with it. Call after the first successful
    /// request, when an automatic search has settled. Returns the protocol
    /// number, `None` when the reply is not understood.
    pub async fn detect_protocol(&mut self) -> Result<Option<u8>, VehicleError> {
        let lines = self.query("ATDPN").await?;
        check_fatal(&lines)?;
        let protocol = parse_protocol_number(&lines);
        self.functional_header = protocol.and_then(functional_header_for);
        Ok(protocol)
    }

    /// Whether table entries with a custom `header` can be read: only on a CAN
    /// protocol, where the header can be put back afterwards.
    pub fn supports_custom_headers(&self) -> bool {
        self.functional_header.is_some()
    }

    /// Sends `ATSH`; anything but `OK` is an error, because a request sent with
    /// the wrong header reaches the wrong ECU.
    async fn set_header(&mut self, header: &str) -> Result<(), VehicleError> {
        let lines = self.query(&format!("ATSH{header}")).await?;
        check_fatal(&lines)?;
        if lines.iter().any(|l| compact(l) == "OK") {
            Ok(())
        } else {
            Err(VehicleError::Obd(format!(
                "adapter refused header {header}: {lines:?}"
            )))
        }
    }

    /// Whether the last [`Elm::read_pid`] got replies for other PIDs only, which
    /// means the adapter and the session are out of step.
    pub fn last_reply_misaligned(&self) -> bool {
        self.misaligned
    }

    /// Reads and discards whatever the adapter sends within `wait`.
    async fn drain(&mut self, wait: Duration) -> Result<(), VehicleError> {
        self.rx.clear();
        let mut chunk = [0u8; 128];
        let outcome = timeout(wait, read_until_quiet(&mut self.io, &mut chunk)).await;
        self.rx.clear();
        match outcome {
            Ok(result) => result,
            Err(_elapsed) => Ok(()),
        }
    }

    /// Sends `cmd`, waits for the `>` prompt for at most `wait`, and returns the
    /// reply lines.
    pub async fn command(
        &mut self,
        cmd: &str,
        wait: Duration,
    ) -> Result<Vec<String>, VehicleError> {
        self.rx.clear();
        self.io
            .write_all(cmd.as_bytes())
            .await
            .map_err(|e| io_err("write to adapter", e))?;
        self.io
            .write_all(b"\r")
            .await
            .map_err(|e| io_err("write to adapter", e))?;
        self.io
            .flush()
            .await
            .map_err(|e| io_err("flush adapter", e))?;
        let raw = timeout(wait, self.read_prompt())
            .await
            .map_err(|_| VehicleError::Obd(format!("no reply to '{cmd}'")))??;
        let lines = parse_lines(&raw);
        if self.trace {
            info!(cmd, ?lines, "obd exchange");
        } else {
            debug!(cmd, ?lines, "obd exchange");
        }
        Ok(lines)
    }

    /// Sends `cmd` with the normal timeout.
    pub async fn query(&mut self, cmd: &str) -> Result<Vec<String>, VehicleError> {
        let wait = self.timeout;
        self.command(cmd, wait).await
    }

    async fn read_prompt(&mut self) -> Result<Vec<u8>, VehicleError> {
        let mut chunk = [0u8; 128];
        loop {
            if let Some(pos) = self.rx.iter().position(|b| *b == b'>') {
                let reply: Vec<u8> = self.rx.drain(..pos).collect();
                self.rx.clear();
                return Ok(reply);
            }
            if self.rx.len() > MAX_REPLY_BYTES {
                self.rx.clear();
                return Err(VehicleError::Obd(
                    "reply longer than 4 KiB without a prompt".into(),
                ));
            }
            let n = self
                .io
                .read(&mut chunk)
                .await
                .map_err(|e| io_err("read from adapter", e))?;
            if n == 0 {
                return Err(VehicleError::Obd("adapter closed the port".into()));
            }
            self.rx.extend_from_slice(&chunk[..n]);
        }
    }

    /// The init script: wake and drain, reset, identify (must be an ELM327 or STN),
    /// no echo, no line feeds, no spaces, headers off, automatic CAN formatting,
    /// protocol, adaptive timing.
    pub async fn init(&mut self, cfg: &ObdConfig) -> Result<(), VehicleError> {
        if cfg.protocol > 0x0C {
            return Err(VehicleError::Config(format!(
                "vehicle.obd.protocol {} is not an ELM327 protocol (0..=12)",
                cfg.protocol
            )));
        }
        // A stray prompt or noise left in the buffer would shift every later reply.
        self.io
            .write_all(b"\r")
            .await
            .map_err(|e| io_err("write to adapter", e))?;
        self.drain(INIT_DRAIN).await?;
        let reset_wait = self.timeout.max(Duration::from_secs(3));
        let lines = self.command("ATZ", reset_wait).await?;
        check_fatal(&lines)?;
        let ident = self.query("ATI").await?;
        check_fatal(&ident)?;
        let is_elm = ident.iter().any(|l| {
            let upper = l.to_ascii_uppercase();
            upper.contains("ELM") || upper.contains("STN")
        });
        if !is_elm {
            return Err(VehicleError::Obd(format!(
                "adapter did not identify as ELM327 or STN: {ident:?}"
            )));
        }
        let protocol = format!("ATSP{:X}", cfg.protocol);
        let script: [(&str, Duration); 7] = [
            ("ATE0", self.timeout),
            ("ATL0", self.timeout),
            ("ATS0", self.timeout),
            ("ATH0", self.timeout),
            ("ATCAF1", self.timeout),
            (protocol.as_str(), self.timeout),
            ("ATAT1", self.timeout),
        ];
        for (cmd, wait) in script {
            let lines = self.command(cmd, wait).await?;
            check_fatal(&lines)?;
        }
        Ok(())
    }

    /// Reads one PID. `Ok(None)` when the ECU gives no data (engine off, PID not
    /// supported, unreadable reply), and for an entry with a custom header on a
    /// protocol where the functional header is not known (nothing is sent).
    pub async fn read_pid(&mut self, def: &PidDef) -> Result<Option<f64>, VehicleError> {
        // Only switch the header when the PID needs one, or when a custom header
        // is still set; otherwise the adapter default applies.
        match &def.header {
            Some(wanted) => {
                if self.functional_header.is_none() {
                    self.misaligned = false;
                    debug!(
                        name = def.name.as_str(),
                        "custom header not usable on this protocol; PID skipped"
                    );
                    return Ok(None);
                }
                if self.header.as_deref() != Some(wanted.as_str()) {
                    self.set_header(wanted).await?;
                    self.header = Some(wanted.clone());
                }
            }
            None => {
                // A custom header is only ever set when the functional one is known.
                if self.header.is_some()
                    && let Some(functional) = self.functional_header
                {
                    self.set_header(functional).await?;
                    self.header = None;
                }
            }
        }
        let lines = self.query(&request(def)).await?;
        check_fatal(&lines)?;
        let prefix = reply_prefix(def);
        let matched = find_all_data(&lines, &prefix)
            .into_iter()
            .find(|data| decode(def, data).is_some());
        self.misaligned = matched.is_none()
            && lines.iter().any(|l| {
                let c = compact(l);
                (c.starts_with("41") || c.starts_with("62")) && !c.starts_with(&prefix)
            });
        Ok(matched.and_then(|data| decode(def, &data)))
    }
}

/// Time the adapter's leftover output is drained after the wake-up `\r`.
const INIT_DRAIN: Duration = Duration::from_millis(200);

/// Reads until the stream ends or fails. Only returns an error; [`Elm::drain`]
/// runs it under a timeout.
async fn read_until_quiet<T: AsyncRead + Unpin>(
    io: &mut T,
    chunk: &mut [u8],
) -> Result<(), VehicleError> {
    loop {
        let n = io
            .read(chunk)
            .await
            .map_err(|e| io_err("read from adapter", e))?;
        if n == 0 {
            return Err(VehicleError::Obd("adapter closed the port".into()));
        }
    }
}

fn io_err(context: &str, source: std::io::Error) -> VehicleError {
    VehicleError::Io {
        context: context.to_string(),
        source,
    }
}

/// Reads the supported-PID bitmaps (0x00, 0x20, 0x40, 0x60, 0x80, 0xA0, 0xC0).
/// `None` when the ECU answers none of them.
async fn probe_supported<T: AsyncRead + AsyncWrite + Unpin>(
    elm: &mut Elm<T>,
    wait: Duration,
) -> Result<Option<BTreeSet<u8>>, VehicleError> {
    let mut set = BTreeSet::new();
    let mut base = 0u8;
    let mut answered = false;
    loop {
        let lines = elm.command(&format!("01{base:02X}"), wait).await?;
        check_fatal(&lines)?;
        // Requests are functional: every emissions ECU answers, each with its own
        // bitmap. The union is what the vehicle supports.
        let replies = find_all_data(&lines, &format!("41{base:02X}"));
        if replies.is_empty() {
            break;
        }
        answered = true;
        for data in &replies {
            set.extend(parse_supported(base, data));
        }
        let more = set.contains(&base.wrapping_add(0x20));
        if !more || base >= 0xC0 {
            break;
        }
        base += 0x20;
    }
    Ok(answered.then_some(set))
}

/// The OBD-II source: serial port, polling, reconnects.
#[derive(Debug, Clone)]
pub struct ObdSource {
    cfg: ObdConfig,
}

impl ObdSource {
    /// Builds the source; nothing is opened until [`VehicleDataSource::run`].
    pub fn new(cfg: ObdConfig) -> Self {
        Self { cfg }
    }
}

#[async_trait]
impl VehicleDataSource for ObdSource {
    fn id(&self) -> DataSource {
        DataSource::Obd2
    }

    async fn run(
        &self,
        sink: mpsc::Sender<VehicleReading>,
        shutdown: Shutdown,
    ) -> ServiceResult<()> {
        if !self.cfg.enabled {
            return Err(ServiceError::not_supported("vehicle.obd.enabled is false"));
        }
        let table = PidTable::builtin()
            .map(|t| t.with_extra_pids(&self.cfg.extra_pids))
            .and_then(|t| t.validate().map(|()| t))
            .map_err(|e| ServiceError::invalid(e.to_string()))?;
        let mut shutdown = shutdown;
        let mut backoff = RECONNECT_BACKOFF;
        let mut failures: u32 = 0;
        loop {
            if shutdown.is_triggered() || sink.is_closed() {
                return Ok(());
            }
            let mut ready = false;
            let result = run_session(&self.cfg, &table, &sink, &mut shutdown, &mut ready).await;
            if ready {
                // A session that got the adapter ready resets the retry schedule.
                failures = 0;
                backoff = RECONNECT_BACKOFF;
            }
            match result {
                Ok(()) => return Ok(()),
                Err(e) => {
                    if failures == 0 {
                        warn!(
                            "OBD-II session ended: {e}; reopening in {}s",
                            backoff.as_secs()
                        );
                    } else {
                        debug!("OBD-II still unavailable (attempt {}): {e}", failures + 1);
                    }
                    failures = failures.saturating_add(1);
                }
            }
            tokio::select! {
                _ = shutdown.wait() => return Ok(()),
                _ = tokio::time::sleep(backoff) => {}
            }
            backoff = next_backoff(backoff);
        }
    }
}

/// The wait after another failed attempt: doubled, at most [`MAX_RECONNECT_BACKOFF`].
fn next_backoff(current: Duration) -> Duration {
    current.saturating_mul(2).min(MAX_RECONNECT_BACKOFF)
}

struct Slot {
    index: usize,
    next: Instant,
}

/// Names of the table entries that cannot be polled because they carry a custom
/// header and the protocol in use does not support one.
fn headers_refused(table: &PidTable, custom_headers: bool) -> Vec<&str> {
    if custom_headers {
        return Vec::new();
    }
    table
        .pids
        .iter()
        .filter(|d| d.header.is_some())
        .map(|d| d.name.as_str())
        .collect()
}

/// How often a slow PID is read while the engine is off; `None`: not at all.
fn engine_off_slow_interval(cfg: &ObdConfig) -> Option<Duration> {
    (cfg.engine_off_interval_ms > 0)
        .then(|| Duration::from_millis(cfg.engine_off_interval_ms.max(cfg.slow_interval_ms)))
}

/// Opens the serial port and polls it until shutdown or an error.
async fn run_session(
    cfg: &ObdConfig,
    table: &PidTable,
    sink: &mpsc::Sender<VehicleReading>,
    shutdown: &mut Shutdown,
    ready: &mut bool,
) -> Result<(), VehicleError> {
    let device = cfg.device.to_string_lossy().into_owned();
    let port = tokio_serial::new(device.as_str(), cfg.baud)
        .open_native_async()
        .map_err(|e| VehicleError::Obd(format!("open {device}: {e}")))?;
    poll_adapter(port, cfg, table, sink, shutdown, ready).await
}

/// [`poll_until_error`], ended at once by shutdown: the protocol search alone may
/// take [`PROTOCOL_SEARCH_WAIT`], longer than the hub waits for its sources. An
/// exchange cut short is harmless, since the next session resets the adapter.
async fn poll_adapter<T: AsyncRead + AsyncWrite + Unpin>(
    io: T,
    cfg: &ObdConfig,
    table: &PidTable,
    sink: &mpsc::Sender<VehicleReading>,
    shutdown: &mut Shutdown,
    ready: &mut bool,
) -> Result<(), VehicleError> {
    tokio::select! {
        _ = shutdown.wait() => Ok(()),
        result = poll_until_error(io, cfg, table, sink, ready) => result,
    }
}

/// One session over an open adapter stream: init, probe, then the poll loop.
/// `ready` is set once the adapter and the ECU have answered. `Ok` means that
/// nobody takes the readings any more.
async fn poll_until_error<T: AsyncRead + AsyncWrite + Unpin>(
    io: T,
    cfg: &ObdConfig,
    table: &PidTable,
    sink: &mpsc::Sender<VehicleReading>,
    ready: &mut bool,
) -> Result<(), VehicleError> {
    let timeout_wait = Duration::from_millis(cfg.timeout_ms.max(50));
    let mut elm = Elm::new(io, timeout_wait, cfg.trace);
    elm.init(cfg).await?;
    let supported = probe_supported(&mut elm, PROTOCOL_SEARCH_WAIT).await?;
    match &supported {
        Some(set) => info!(
            count = set.len(),
            "OBD-II adapter ready; ECU lists {set:02X?}"
        ),
        None => info!("OBD-II adapter ready; ECU gave no supported-PID bitmap, polling all"),
    }
    // The search has settled: learn the protocol, for the functional header.
    let protocol = elm.detect_protocol().await?;
    info!(
        protocol = ?protocol,
        custom_headers = elm.supports_custom_headers(),
        "OBD-II protocol in use (ATDPN)"
    );
    *ready = true;

    let now = Instant::now();
    let mut unsupported: Vec<&str> = Vec::new();
    let refused = headers_refused(table, elm.supports_custom_headers());
    if !refused.is_empty() {
        if HEADER_REFUSAL_LOGGED.swap(true, Ordering::Relaxed) {
            debug!(?refused, ?protocol, "PIDs with a custom header skipped");
        } else {
            warn!(
                ?refused,
                ?protocol,
                "PID table entries with a custom header are skipped: the protocol \
                 in use is not CAN (6..=9), so the functional header is not known"
            );
        }
    }
    let mut slots: Vec<Slot> = table
        .pids
        .iter()
        .enumerate()
        .filter(|(_, d)| d.header.is_none() || elm.supports_custom_headers())
        .filter(|(_, d)| {
            let keep = d.mode != 0x01
                || supported
                    .as_ref()
                    .is_none_or(|s| u8::try_from(d.pid).is_ok_and(|p| s.contains(&p)));
            if !keep {
                unsupported.push(d.name.as_str());
            }
            keep
        })
        .map(|(index, _)| Slot { index, next: now })
        .collect();
    if !unsupported.is_empty() {
        info!(?unsupported, "table PIDs the ECU does not list; not polled");
    }
    if slots.is_empty() {
        return Err(VehicleError::Obd(
            "ECU supports none of the configured PIDs".into(),
        ));
    }
    let fast_ms = cfg.fast_interval_ms.max(50);
    let fast = Duration::from_millis(fast_ms);
    let slow = Duration::from_millis(cfg.slow_interval_ms.max(50));
    let engine_off_slow = engine_off_slow_interval(cfg);
    let mut engine = EngineWatch::new(engine_off_polls(fast_ms));
    // The last fuel level and when it was read; repeated while the engine is off.
    let mut fuel: Option<(Instant, VehicleSample)> = None;
    let mut misaligned: u32 = 0;

    loop {
        let Some((pos, due)) = slots
            .iter()
            .enumerate()
            .min_by_key(|(_, s)| s.next)
            .map(|(i, s)| (i, s.next))
        else {
            return Ok(());
        };
        sleep_until(due).await;
        if sink.is_closed() {
            return Ok(());
        }
        let def = &table.pids[slots[pos].index];
        let is_rpm = def.sample == "engine_rpm";
        let paused = cfg.pause_when_engine_off && !engine.running();
        if paused && !is_rpm && (def.group == Group::Fast || engine_off_slow.is_none()) {
            slots[pos].next = Instant::now() + ENGINE_OFF_PROBE;
            continue;
        }
        let value = elm.read_pid(def).await?;
        if elm.last_reply_misaligned() {
            misaligned += 1;
            if misaligned >= MAX_MISALIGNED {
                return Err(VehicleError::Obd(format!(
                    "{misaligned} replies in a row were for other PIDs; restarting the session"
                )));
            }
        } else {
            misaligned = 0;
        }
        // Auto start-stop holds 0 rpm for a whole stop at a light: the engine
        // counts as off only after about a minute of zero or missing readings.
        if is_rpm && let Some(running) = engine.observe(value) {
            info!(running, "engine state changed (from RPM)");
            if running {
                // The engine-off gaps are long: read everything again now.
                let now = Instant::now();
                for slot in &mut slots {
                    slot.next = slot.next.min(now);
                }
            }
        }
        let paused = cfg.pause_when_engine_off && !engine.running();
        if let Some(v) = value {
            match sample_for(&def.sample, v) {
                Some(sample) => {
                    if matches!(sample, VehicleSample::FuelLevelPct(_)) {
                        fuel = Some((Instant::now(), sample.clone()));
                    }
                    let reading = VehicleReading::now(DataSource::Obd2, sample);
                    if sink.send(reading).await.is_err() {
                        return Ok(());
                    }
                }
                None => debug!(name = def.name.as_str(), "sample name not mapped"),
            }
        } else {
            debug!(name = def.name.as_str(), "no data");
            if def.sample == "fuel_level_pct" {
                fuel = None;
            }
        }
        // The fuel level hardly moves with the engine off, but it is then read less
        // often than `vehicle.max_age_ms`. Repeating it with the RPM probe keeps
        // the level and the derived range available while the truck is parked.
        if is_rpm
            && paused
            && let Some((read_at, sample)) = &fuel
            && read_at.elapsed() <= FUEL_HOLD
        {
            let reading = VehicleReading::now(DataSource::Obd2, sample.clone());
            if sink.send(reading).await.is_err() {
                return Ok(());
            }
        }
        let next_gap = match def.group {
            _ if paused && is_rpm => ENGINE_OFF_PROBE,
            Group::Slow if paused => engine_off_slow.unwrap_or(ENGINE_OFF_PROBE),
            Group::Fast => fast,
            Group::Slow => slow,
        };
        slots[pos].next = Instant::now() + next_gap;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use tokio::io::DuplexStream;

    fn def(mode: u8, pid: u16, bytes: u8, scale: f64, offset: f64) -> PidDef {
        PidDef {
            name: "t".into(),
            mode,
            pid,
            bytes,
            scale,
            offset,
            sample: "engine_rpm".into(),
            group: Group::Fast,
            header: None,
            note: String::new(),
        }
    }

    fn table_def(name: &str) -> PidDef {
        PidTable::builtin()
            .unwrap()
            .pids
            .into_iter()
            .find(|d| d.name == name)
            .unwrap()
    }

    fn lines(text: &[&str]) -> Vec<String> {
        text.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn builtin_table_is_valid_and_maps_every_sample() {
        let t = PidTable::builtin().unwrap();
        t.validate().unwrap();
        assert!(t.pids.len() >= 12);
        assert!(t.pids.iter().all(|d| d.mode == 0x01));
        assert!(t.pids.iter().any(|d| d.group == Group::Fast));
    }

    #[test]
    fn standard_formulas_decode_as_published() {
        // RPM (256A+B)/4: 1A F8 -> 1726
        let rpm = table_def("engine_rpm");
        assert_eq!(decode(&rpm, &[0x1A, 0xF8]), Some(1726.0));
        // Fuel level 100/255*A: 7F -> 49.8 %
        let fuel = table_def("fuel_level");
        assert!((decode(&fuel, &[0x7F]).unwrap() - 49.803_921).abs() < 1e-4);
        // Coolant A-40: 5A -> 50 C
        assert_eq!(decode(&table_def("coolant_temp"), &[0x5A]), Some(50.0));
        // Odometer (A*2^24+B*2^16+C*2^8+D)/10: 00 0F 42 40 -> 100000 km
        assert!(
            (decode(&table_def("odometer"), &[0x00, 0x0F, 0x42, 0x40]).unwrap() - 100_000.0).abs()
                < 1e-6
        );
        // Fuel rate (256A+B)/20: 0C 80 -> 160 L/h
        assert_eq!(
            decode(&table_def("engine_fuel_rate"), &[0x0C, 0x80]),
            Some(160.0)
        );
        // Voltage (256A+B)/1000: 38 4D -> 14.413 V
        assert!(
            (decode(&table_def("control_module_voltage"), &[0x38, 0x4D]).unwrap() - 14.413).abs()
                < 1e-9
        );
        // Speed A: 3C -> 60 km/h -> 16.67 m/s
        match sample_for(
            "speed_kmh",
            decode(&table_def("vehicle_speed"), &[0x3C]).unwrap(),
        ) {
            Some(VehicleSample::SpeedMps(v)) => assert!((v - 16.666_67).abs() < 1e-4),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn decode_refuses_short_data_and_non_finite_results() {
        let rpm = def(1, 0x0C, 2, 0.25, 0.0);
        assert_eq!(decode(&rpm, &[0x1A]), None);
        // 255 * f64::MAX overflows to infinity and must be refused
        let overflow = def(1, 0x0C, 1, f64::MAX, 0.0);
        assert_eq!(decode(&overflow, &[0xFF]), None);
    }

    #[test]
    fn request_and_prefix_shapes() {
        assert_eq!(request(&table_def("engine_rpm")), "010C");
        assert_eq!(reply_prefix(&table_def("engine_rpm")), "410C");
        let did = def(0x22, 0xF190, 2, 1.0, 0.0);
        assert_eq!(request(&did), "22F190");
        assert_eq!(reply_prefix(&did), "62F190");
    }

    #[test]
    fn response_parsing_ignores_echo_noise_and_other_pids() {
        let rpm = table_def("engine_rpm");
        let reply = lines(&["SEARCHING...", "41 0C 1A F8"]);
        assert_eq!(parse_response(&rpm, &reply), Some(vec![0x1A, 0xF8]));
        assert_eq!(parse_response(&rpm, &lines(&["NO DATA"])), None);
        assert_eq!(parse_response(&rpm, &lines(&["41 0D 3C"])), None);
        assert_eq!(parse_response(&rpm, &lines(&["?"])), None);
        // lower case and missing spaces are accepted
        assert_eq!(
            parse_response(&rpm, &lines(&["410c1af8"])),
            Some(vec![0x1A, 0xF8])
        );
    }

    #[test]
    fn hex_parsing_is_strict() {
        assert_eq!(parse_hex("1AF8"), Some(vec![0x1A, 0xF8]));
        assert_eq!(parse_hex("1AF"), None);
        assert_eq!(parse_hex("1G"), None);
        assert_eq!(parse_hex(""), Some(vec![]));
    }

    #[test]
    fn supported_bitmap_matches_the_standard_example() {
        // BE 3F A8 13 is the classic PID 00 example.
        let s = parse_supported(0x00, &[0xBE, 0x3F, 0xA8, 0x13]);
        for pid in [0x01u8, 0x0C, 0x0D, 0x11, 0x13, 0x15, 0x1C, 0x1F, 0x20] {
            assert!(s.contains(&pid), "pid {pid:02X} missing");
        }
        assert!(!s.contains(&0x02));
        assert!(!s.contains(&0x21));
        assert!(parse_supported(0x00, &[0x00, 0x00]).is_empty());
    }

    #[test]
    fn sample_mapping_covers_extras_and_rejects_junk() {
        assert_eq!(
            sample_for("extra:obd_pid_7f_raw", 3.0),
            Some(VehicleSample::Extra {
                name: "obd_pid_7f_raw".into(),
                value: 3.0
            })
        );
        assert_eq!(sample_for("extra:", 1.0), None);
        assert_eq!(sample_for("nonsense", 1.0), None);
    }

    #[test]
    fn extra_pids_are_added_once() {
        let t = PidTable::builtin().unwrap().with_extra_pids(&[0x0C, 0x7F]);
        assert_eq!(
            t.pids
                .iter()
                .filter(|d| d.mode == 1 && d.pid == 0x0C)
                .count(),
            1
        );
        let extra = t.pids.iter().find(|d| d.pid == 0x7F).unwrap();
        assert_eq!(extra.sample, "extra:obd_pid_7f_raw");
        assert!(t.validate().is_ok());
    }

    #[test]
    fn invalid_tables_are_refused() {
        let bad_mode = "[[pid]]\nname=\"x\"\nmode=2\npid=1\nbytes=1\nscale=1.0\nsample=\"engine_rpm\"\ngroup=\"fast\"\n";
        assert!(PidTable::from_toml(bad_mode).is_err());
        let bad_sample = "[[pid]]\nname=\"x\"\nmode=1\npid=1\nbytes=1\nscale=1.0\nsample=\"nope\"\ngroup=\"fast\"\n";
        assert!(PidTable::from_toml(bad_sample).is_err());
        let bad_header = "[[pid]]\nname=\"x\"\nmode=34\npid=4660\nbytes=1\nscale=1.0\nsample=\"engine_rpm\"\ngroup=\"slow\"\nheader=\"XYZ\"\n";
        assert!(PidTable::from_toml(bad_header).is_err());
        let good_mode22 = "[[pid]]\nname=\"x\"\nmode=34\npid=4660\nbytes=2\nscale=0.1\nsample=\"extra:obd_x\"\ngroup=\"slow\"\nheader=\"7E0\"\n";
        assert!(PidTable::from_toml(good_mode22).is_ok());
    }

    type CommandLog = std::sync::Arc<std::sync::Mutex<Vec<String>>>;

    /// A fake ELM327: answers each CR-terminated command from a map, `?` otherwise.
    async fn fake_elm(io: DuplexStream, answers: HashMap<&'static str, &'static str>) {
        fake_elm_logged(io, answers, CommandLog::default()).await;
    }

    /// [`fake_elm`] that also records every command it receives.
    async fn fake_elm_logged(
        io: DuplexStream,
        answers: HashMap<&'static str, &'static str>,
        log: CommandLog,
    ) {
        fake_elm_shared(io, Answers::new(answers.into()), log).await;
    }

    type Answers = std::sync::Arc<std::sync::Mutex<HashMap<&'static str, &'static str>>>;

    /// [`fake_elm_logged`] with answers the test can change while it runs.
    async fn fake_elm_shared(mut io: DuplexStream, answers: Answers, log: CommandLog) {
        let mut pending: Vec<u8> = Vec::new();
        let mut chunk = [0u8; 64];
        loop {
            let n = match io.read(&mut chunk).await {
                Ok(0) | Err(_) => return,
                Ok(n) => n,
            };
            pending.extend_from_slice(&chunk[..n]);
            while let Some(pos) = pending.iter().position(|b| *b == b'\r') {
                let cmd: Vec<u8> = pending.drain(..=pos).collect();
                let cmd = String::from_utf8_lossy(&cmd).trim().to_ascii_uppercase();
                log.lock().unwrap().push(cmd.clone());
                let reply = answers
                    .lock()
                    .unwrap()
                    .get(cmd.as_str())
                    .copied()
                    .unwrap_or("?");
                if io
                    .write_all(format!("{reply}\r\r>").as_bytes())
                    .await
                    .is_err()
                {
                    return;
                }
            }
        }
    }

    fn fake_answers() -> HashMap<&'static str, &'static str> {
        HashMap::from([
            ("ATZ", "\r\nELM327 v1.5\r\n"),
            ("ATI", "ELM327 v1.5"),
            ("ATE0", "OK"),
            ("ATL0", "OK"),
            ("ATS0", "OK"),
            ("ATH0", "OK"),
            ("ATCAF1", "OK"),
            ("ATSP0", "OK"),
            ("ATAT1", "OK"),
            ("ATDPN", "A6"),
            // two ECUs answer the functional request: the second one is the
            // small bitmap that used to hide the PCM's PIDs
            ("0100", "SEARCHING...\r41 00 80 00 00 00\r41 00 BE 3F A8 13"),
            ("0120", "NO DATA"),
            ("010C", "41 0C 1A F8"),
            ("010D", "41 0D 3C"),
            ("012F", "41 2F 7F"),
            ("0105", "41 05 5A"),
            ("0142", "41 42 38 4D"),
            ("01A6", "41 A6 00 0F 42 40"),
        ])
    }

    #[tokio::test]
    async fn elm_init_and_reads_against_fake_adapter() {
        let (client, server) = tokio::io::duplex(4096);
        tokio::spawn(fake_elm(server, fake_answers()));
        let mut elm = Elm::new(client, Duration::from_millis(500), false);
        let cfg = ObdConfig::default();
        elm.init(&cfg).await.unwrap();
        let supported = probe_supported(&mut elm, Duration::from_secs(1))
            .await
            .unwrap()
            .expect("bitmap");
        assert!(supported.contains(&0x0C));
        assert!(supported.contains(&0x0D));
        assert_eq!(
            elm.read_pid(&table_def("engine_rpm")).await.unwrap(),
            Some(1726.0)
        );
        assert_eq!(
            elm.read_pid(&table_def("fuel_level"))
                .await
                .unwrap()
                .map(|v| v.round()),
            Some(50.0)
        );
        assert_eq!(
            elm.read_pid(&table_def("coolant_temp")).await.unwrap(),
            Some(50.0)
        );
        assert_eq!(
            elm.read_pid(&table_def("control_module_voltage"))
                .await
                .unwrap(),
            Some(14.413)
        );
        assert_eq!(
            elm.read_pid(&table_def("odometer")).await.unwrap(),
            Some(100_000.0)
        );
        // not in the fake: "?" -> no data, not an error
        assert_eq!(
            elm.read_pid(&table_def("intake_air_temp")).await.unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn fatal_adapter_messages_end_the_read() {
        let mut answers = fake_answers();
        answers.insert("010C", "UNABLE TO CONNECT");
        let (client, server) = tokio::io::duplex(4096);
        tokio::spawn(fake_elm(server, answers));
        let mut elm = Elm::new(client, Duration::from_millis(500), false);
        assert!(elm.read_pid(&table_def("engine_rpm")).await.is_err());
    }

    #[tokio::test]
    async fn bus_init_ok_is_progress_and_bus_init_error_is_fatal() {
        for (reply, want) in [
            ("BUS INIT: OK\r41 0C 1A F8", Some(1726.0)),
            ("BUS INIT: ...OK\r41 0C 1A F8", Some(1726.0)),
            ("BUS INIT: ERROR", None),
            ("BUS INIT: ...ERROR", None),
        ] {
            let mut answers = fake_answers();
            answers.insert("010C", reply);
            let (client, server) = tokio::io::duplex(4096);
            tokio::spawn(fake_elm(server, answers));
            let mut elm = Elm::new(client, Duration::from_millis(500), false);
            let got = elm.read_pid(&table_def("engine_rpm")).await;
            match want {
                Some(rpm) => assert_eq!(got.unwrap(), Some(rpm), "{reply}"),
                None => assert!(got.is_err(), "{reply}"),
            }
        }
        assert_eq!(parse_lines(b"BUS INIT: OK\r41 0C 1A F8\r"), ["41 0C 1A F8"]);
    }

    /// A session against the fake adapter under paused time.
    struct Bench {
        answers: Answers,
        log: CommandLog,
        readings: std::sync::Arc<std::sync::Mutex<Vec<VehicleSample>>>,
        stop: carlink_core::ShutdownHandle,
        session: tokio::task::JoinHandle<Result<(), VehicleError>>,
    }

    impl Bench {
        fn start(cfg: ObdConfig, answers: HashMap<&'static str, &'static str>) -> Self {
            let answers = Answers::new(answers.into());
            let log = CommandLog::default();
            let (client, server) = tokio::io::duplex(4096);
            tokio::spawn(fake_elm_shared(server, answers.clone(), log.clone()));
            let (sink, mut rx) = mpsc::channel(64);
            let readings = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let store = readings.clone();
            tokio::spawn(async move {
                while let Some(r) = rx.recv().await {
                    let r: VehicleReading = r;
                    store.lock().unwrap().push(r.sample);
                }
            });
            let (stop, mut shutdown) = carlink_core::ShutdownHandle::new();
            let session = tokio::spawn(async move {
                let table = PidTable::builtin().unwrap();
                let mut ready = false;
                poll_adapter(client, &cfg, &table, &sink, &mut shutdown, &mut ready).await
            });
            Self {
                answers,
                log,
                readings,
                stop,
                session,
            }
        }

        /// Lets `secs` pass and returns the commands and readings of that time.
        async fn pass(&self, secs: u64) -> (Vec<String>, Vec<VehicleSample>) {
            self.log.lock().unwrap().clear();
            self.readings.lock().unwrap().clear();
            tokio::time::sleep(Duration::from_secs(secs)).await;
            (sent(&self.log), self.readings.lock().unwrap().clone())
        }

        async fn finish(self) {
            self.stop.trigger();
            self.session.await.unwrap().unwrap();
        }
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_interrupts_the_protocol_search() {
        let mut answers = fake_answers();
        answers.remove("0100");
        let (client, mut server) = tokio::io::duplex(4096);
        // Answers the init script, then leaves the protocol search pending.
        tokio::spawn(async move {
            let mut pending = String::new();
            let mut chunk = [0u8; 64];
            while let Ok(n @ 1..) = server.read(&mut chunk).await {
                pending.push_str(&String::from_utf8_lossy(&chunk[..n]));
                while let Some(end) = pending.find('\r') {
                    let cmd: String = pending.drain(..=end).collect();
                    if let Some(reply) = answers.get(cmd.trim()) {
                        let reply = format!("{reply}\r\r>");
                        server.write_all(reply.as_bytes()).await.unwrap();
                    }
                }
            }
        });
        let (sink, _rx) = mpsc::channel(4);
        let (stop, mut shutdown) = carlink_core::ShutdownHandle::new();
        let session = tokio::spawn(async move {
            let table = PidTable::builtin().unwrap();
            let mut ready = false;
            let cfg = ObdConfig::default();
            poll_adapter(client, &cfg, &table, &sink, &mut shutdown, &mut ready).await
        });
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert!(!session.is_finished(), "still searching");
        stop.trigger();
        timeout(Duration::from_millis(100), session)
            .await
            .expect("shutdown must not wait for the search")
            .unwrap()
            .unwrap();
    }

    fn count(commands: &[String], cmd: &str) -> usize {
        commands.iter().filter(|c| *c == cmd).count()
    }

    fn fuel_readings(samples: &[VehicleSample]) -> usize {
        samples
            .iter()
            .filter(|s| matches!(s, VehicleSample::FuelLevelPct(_)))
            .count()
    }

    /// The fake truck with the ignition on and the engine off.
    fn engine_off_answers() -> HashMap<&'static str, &'static str> {
        let mut answers = fake_answers();
        // lists fuel level (2F) too
        answers.insert("0100", "41 00 BE 3F A8 13");
        answers.insert("0120", "41 20 00 02 00 00");
        answers.insert("010C", "41 0C 00 00");
        answers
    }

    #[tokio::test(start_paused = true)]
    async fn slow_pids_are_polled_less_but_not_stopped_with_the_engine_off() {
        let bench = Bench::start(ObdConfig::default(), engine_off_answers());
        // the first 50 s still count as running: 5 s slow, 0.5 s fast
        let (commands, _) = bench.pass(50).await;
        assert!(count(&commands, "012F") >= 9, "{commands:?}");
        assert!(count(&commands, "010D") >= 90);
        bench.pass(30).await;
        // engine off: fuel every 30 s, RPM every 2 s, no speed
        let (commands, readings) = bench.pass(90).await;
        let polls = count(&commands, "012F");
        assert!((2..=4).contains(&polls), "{polls} fuel polls");
        let probes = count(&commands, "010C");
        assert!((44..=46).contains(&probes), "{probes} RPM probes");
        assert_eq!(count(&commands, "010D"), 0);
        // the fuel level is repeated with each RPM probe in between
        assert!(fuel_readings(&readings) >= 44);

        // engine started: everything is read again at once
        bench.answers.lock().unwrap().insert("010C", "41 0C 1A F8");
        let (commands, _) = bench.pass(3).await;
        assert!(count(&commands, "012F") >= 1);
        assert!(count(&commands, "010D") >= 1);
        bench.finish().await;
    }

    #[tokio::test(start_paused = true)]
    async fn fuel_without_data_is_not_repeated_with_the_engine_off() {
        let bench = Bench::start(ObdConfig::default(), engine_off_answers());
        bench.pass(80).await;
        bench.answers.lock().unwrap().insert("012F", "NO DATA");
        bench.pass(35).await;
        // well inside FUEL_HOLD of the last good reading
        let (_, readings) = bench.pass(10).await;
        assert_eq!(fuel_readings(&readings), 0);
        bench.finish().await;
    }

    #[tokio::test(start_paused = true)]
    async fn zero_engine_off_interval_stops_the_slow_pids() {
        let cfg = ObdConfig {
            engine_off_interval_ms: 0,
            ..ObdConfig::default()
        };
        let bench = Bench::start(cfg, engine_off_answers());
        bench.pass(80).await;
        let (commands, readings) = bench.pass(60).await;
        assert_eq!(count(&commands, "012F"), 0);
        assert!(count(&commands, "010C") >= 29);
        // the last level is repeated for a while, then no more
        assert!(fuel_readings(&readings) > 0);
        let (_, late) = bench.pass(30).await;
        assert_eq!(fuel_readings(&late), 0);
        bench.finish().await;
    }

    #[test]
    fn engine_off_interval_is_never_faster_than_the_slow_one() {
        let interval = |off, slow| {
            engine_off_slow_interval(&ObdConfig {
                engine_off_interval_ms: off,
                slow_interval_ms: slow,
                ..ObdConfig::default()
            })
        };
        assert_eq!(interval(30_000, 5_000), Some(Duration::from_secs(30)));
        assert_eq!(interval(1_000, 45_000), Some(Duration::from_secs(45)));
        assert_eq!(interval(0, 5_000), None);
    }

    #[tokio::test]
    async fn silent_adapter_times_out() {
        let (client, _server) = tokio::io::duplex(4096);
        let mut elm = Elm::new(client, Duration::from_millis(50), false);
        assert!(elm.query("0100").await.is_err());
    }

    #[tokio::test]
    async fn closed_port_is_an_error() {
        let (client, server) = tokio::io::duplex(64);
        drop(server);
        let mut elm = Elm::new(client, Duration::from_millis(200), false);
        assert!(elm.query("0100").await.is_err());
    }

    #[tokio::test]
    async fn mode22_switches_the_header_and_back() {
        let mut answers = fake_answers();
        answers.insert("ATSH7E0", "OK");
        answers.insert("ATSH7DF", "OK");
        answers.insert("22F190", "62 F1 90 41 42");
        let (client, server) = tokio::io::duplex(4096);
        tokio::spawn(fake_elm(server, answers));
        let mut elm = Elm::new(client, Duration::from_millis(500), false);
        assert_eq!(elm.detect_protocol().await.unwrap(), Some(6));
        let did = did_with_header("7E0");
        assert_eq!(
            elm.read_pid(&did).await.unwrap(),
            Some(f64::from(0x4142u16))
        );
        assert_eq!(elm.header.as_deref(), Some("7E0"));
        assert_eq!(
            elm.read_pid(&table_def("engine_rpm")).await.unwrap(),
            Some(1726.0)
        );
        // back to the adapter default: the custom header is cleared
        assert_eq!(elm.header, None);
    }

    fn did_with_header(header: &str) -> PidDef {
        PidDef {
            name: "did".into(),
            mode: 0x22,
            pid: 0xF190,
            bytes: 2,
            scale: 1.0,
            offset: 0.0,
            sample: "extra:obd_did_f190".into(),
            group: Group::Slow,
            header: Some(header.into()),
            note: String::new(),
        }
    }

    fn sent(log: &CommandLog) -> Vec<String> {
        log.lock().unwrap().clone()
    }

    #[tokio::test]
    async fn header_is_restored_for_29_bit_can() {
        let mut answers = fake_answers();
        answers.insert("ATDPN", "A7");
        answers.insert("ATSH18DA10F1", "OK");
        answers.insert("ATSH18DB33F1", "OK");
        answers.insert("22F190", "62 F1 90 41 42");
        let log = CommandLog::default();
        let (client, server) = tokio::io::duplex(4096);
        tokio::spawn(fake_elm_logged(server, answers, log.clone()));
        let mut elm = Elm::new(client, Duration::from_millis(500), false);
        assert_eq!(elm.detect_protocol().await.unwrap(), Some(7));
        assert!(elm.supports_custom_headers());
        let did = did_with_header("18DA10F1");
        assert_eq!(
            elm.read_pid(&did).await.unwrap(),
            Some(f64::from(0x4142u16))
        );
        // the same header is not sent twice
        assert_eq!(
            elm.read_pid(&did).await.unwrap(),
            Some(f64::from(0x4142u16))
        );
        assert_eq!(
            elm.read_pid(&table_def("engine_rpm")).await.unwrap(),
            Some(1726.0)
        );
        assert_eq!(elm.header, None);
        assert_eq!(
            sent(&log),
            [
                "ATDPN",
                "ATSH18DA10F1",
                "22F190",
                "22F190",
                "ATSH18DB33F1",
                "010C"
            ]
        );
    }

    #[tokio::test]
    async fn custom_headers_are_refused_off_can_and_before_detection() {
        for dpn in [Some("3"), Some("A5"), Some("A0"), Some("?"), None] {
            let mut answers = fake_answers();
            answers.insert("ATSH7E0", "OK");
            answers.insert("22F190", "62 F1 90 41 42");
            if let Some(reply) = dpn {
                answers.insert("ATDPN", reply);
            }
            let log = CommandLog::default();
            let (client, server) = tokio::io::duplex(4096);
            tokio::spawn(fake_elm_logged(server, answers, log.clone()));
            let mut elm = Elm::new(client, Duration::from_millis(500), false);
            if dpn.is_some() {
                elm.detect_protocol().await.unwrap();
            }
            assert!(!elm.supports_custom_headers(), "ATDPN {dpn:?}");
            // skipped: no data, no ATSH and no request on the wire
            assert_eq!(elm.read_pid(&did_with_header("7E0")).await.unwrap(), None);
            assert!(!elm.last_reply_misaligned());
            // mode 01 keeps working, with no header command at all
            assert_eq!(
                elm.read_pid(&table_def("engine_rpm")).await.unwrap(),
                Some(1726.0)
            );
            assert!(
                sent(&log)
                    .iter()
                    .all(|c| !c.starts_with("ATSH") && c != "22F190"),
                "ATDPN {dpn:?}: {:?}",
                sent(&log)
            );
        }
    }

    #[tokio::test]
    async fn a_refused_header_command_is_an_error() {
        // the fake answers "?" to the ATSH it does not know
        let mut answers = fake_answers();
        answers.insert("22F190", "62 F1 90 41 42");
        let (client, server) = tokio::io::duplex(4096);
        tokio::spawn(fake_elm(server, answers));
        let mut elm = Elm::new(client, Duration::from_millis(500), false);
        elm.detect_protocol().await.unwrap();
        assert!(matches!(
            elm.read_pid(&did_with_header("7E0")).await,
            Err(VehicleError::Obd(_))
        ));
        assert_eq!(elm.header, None);
    }

    #[test]
    fn protocol_numbers_and_functional_headers() {
        assert_eq!(parse_protocol_number(&lines(&["A6"])), Some(6));
        assert_eq!(parse_protocol_number(&lines(&["6"])), Some(6));
        assert_eq!(parse_protocol_number(&lines(&["a7"])), Some(7));
        assert_eq!(parse_protocol_number(&lines(&["A"])), Some(10));
        assert_eq!(parse_protocol_number(&lines(&["AA"])), Some(10));
        assert_eq!(parse_protocol_number(&lines(&["ATDPN", "A8"])), Some(8));
        assert_eq!(parse_protocol_number(&lines(&["?"])), None);
        assert_eq!(parse_protocol_number(&lines(&["OK"])), None);
        assert_eq!(parse_protocol_number(&[]), None);
        assert_eq!(functional_header_for(6), Some("7DF"));
        assert_eq!(functional_header_for(8), Some("7DF"));
        assert_eq!(functional_header_for(7), Some("18DB33F1"));
        assert_eq!(functional_header_for(9), Some("18DB33F1"));
        for other in [0u8, 1, 2, 3, 4, 5, 10, 11, 12, 255] {
            assert_eq!(functional_header_for(other), None);
        }
    }

    #[test]
    fn table_entries_with_a_header_are_named_when_refused() {
        let table = PidTable {
            pids: vec![table_def("engine_rpm"), did_with_header("7E0")],
        };
        assert_eq!(headers_refused(&table, false), ["did"]);
        assert!(headers_refused(&table, true).is_empty());
        assert!(headers_refused(&PidTable::builtin().unwrap(), false).is_empty());
    }

    #[test]
    fn engine_counts_as_off_only_after_a_minute_of_zero_rpm() {
        assert_eq!(engine_off_polls(500), 120);
        assert_eq!(engine_off_polls(50), 1200);
        assert_eq!(engine_off_polls(30_000), 3);
        assert_eq!(engine_off_polls(120_000), 3);
        assert_eq!(engine_off_polls(0), 60_000);

        let mut engine = EngineWatch::new(engine_off_polls(500));
        assert!(engine.running());
        assert_eq!(engine.observe(Some(800.0)), None);
        // 119 zero or missing readings: still running
        for i in 0..119 {
            let rpm = if i % 2 == 0 { Some(0.0) } else { None };
            assert_eq!(engine.observe(rpm), None, "reading {i}");
            assert!(engine.running());
        }
        // the 120th switches to off, once
        assert_eq!(engine.observe(Some(0.0)), Some(false));
        assert!(!engine.running());
        assert_eq!(engine.observe(None), None);
        // one positive reading means running again
        assert_eq!(engine.observe(Some(650.0)), Some(true));
        assert!(engine.running());
    }

    #[test]
    fn ten_zero_rpm_readings_at_500_ms_do_not_pause_polling() {
        // an auto start-stop halt of five seconds
        let mut engine = EngineWatch::new(engine_off_polls(500));
        engine.observe(Some(700.0));
        for _ in 0..10 {
            assert_eq!(engine.observe(Some(0.0)), None);
            assert!(engine.running());
        }
        // the restart clears the count: another short halt does not add up
        assert_eq!(engine.observe(Some(900.0)), None);
        for _ in 0..115 {
            engine.observe(Some(0.0));
        }
        assert!(engine.running());
    }

    #[test]
    fn reconnect_backoff_is_capped_at_fifteen_seconds() {
        let mut backoff = RECONNECT_BACKOFF;
        let mut waits = Vec::new();
        for _ in 0..5 {
            waits.push(backoff.as_secs());
            backoff = next_backoff(backoff);
        }
        assert_eq!(waits, [5, 10, 15, 15, 15]);
        assert_eq!(ENGINE_OFF_PROBE, Duration::from_secs(2));
    }

    #[test]
    fn multi_ecu_replies_are_all_kept() {
        let lines = lines(&["41 00 80 00 00 00", "41 00 BE 3F A8 13"]);
        let all = find_all_data(&lines, "4100");
        assert_eq!(all.len(), 2);
        assert_eq!(find_data(&lines, "4100"), Some(vec![0x80, 0, 0, 0]));
    }

    #[test]
    fn multi_frame_reply_is_joined() {
        // ISO-TP: length line, then indexed consecutive frames
        let reply = lines(&["014", "0: 62 F1 90 41 42 43 44", "1: 45 46 47"]);
        assert_eq!(
            find_data(&reply, "62F190"),
            Some(vec![0x41, 0x42, 0x43, 0x44, 0x45, 0x46, 0x47])
        );
        // an unindexed line after the first frame ends the reply
        let mixed = lines(&["0: 62 F1 90 41", "41 0C 1A F8", "1: 42"]);
        assert_eq!(find_data(&mixed, "62F190"), Some(vec![0x41]));
    }

    #[test]
    fn parse_response_skips_a_short_reply_for_the_first_decodable_one() {
        let rpm = table_def("engine_rpm"); // needs two bytes
        let reply = lines(&["41 0C 1A", "41 0C 1A F8"]);
        assert_eq!(parse_response(&rpm, &reply), Some(vec![0x1A, 0xF8]));
    }

    #[tokio::test]
    async fn misaligned_replies_are_flagged() {
        let mut answers = fake_answers();
        answers.insert("010C", "41 0D 3C");
        let (client, server) = tokio::io::duplex(4096);
        tokio::spawn(fake_elm(server, answers.clone()));
        let mut elm = Elm::new(client, Duration::from_millis(500), false);
        assert_eq!(elm.read_pid(&table_def("engine_rpm")).await.unwrap(), None);
        assert!(elm.last_reply_misaligned());
        // a clean reply clears the flag
        answers.insert("010C", "41 0C 1A F8");
        let (client, server) = tokio::io::duplex(4096);
        tokio::spawn(fake_elm(server, answers));
        let mut elm = Elm::new(client, Duration::from_millis(500), false);
        assert_eq!(
            elm.read_pid(&table_def("engine_rpm")).await.unwrap(),
            Some(1726.0)
        );
        assert!(!elm.last_reply_misaligned());
    }

    #[tokio::test]
    async fn init_refuses_an_unknown_protocol_and_a_non_elm_adapter() {
        let (client, server) = tokio::io::duplex(4096);
        tokio::spawn(fake_elm(server, fake_answers()));
        let mut elm = Elm::new(client, Duration::from_millis(500), false);
        let bad = ObdConfig {
            protocol: 16,
            ..ObdConfig::default()
        };
        assert!(matches!(elm.init(&bad).await, Err(VehicleError::Config(_))));

        let mut answers = fake_answers();
        answers.insert("ATI", "?");
        let (client, server) = tokio::io::duplex(4096);
        tokio::spawn(fake_elm(server, answers));
        let mut elm = Elm::new(client, Duration::from_millis(500), false);
        assert!(matches!(
            elm.init(&ObdConfig::default()).await,
            Err(VehicleError::Obd(_))
        ));
    }

    #[tokio::test]
    async fn disabled_source_refuses_to_run() {
        let src = ObdSource::new(ObdConfig::default());
        let (sink, _rx) = mpsc::channel(1);
        let (_h, shutdown) = carlink_core::ShutdownHandle::new();
        assert!(src.run(sink, shutdown).await.is_err());
    }
}
