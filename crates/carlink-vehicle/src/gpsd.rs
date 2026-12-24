//! gpsd client (optional USB GNSS receiver).
//!
//! Protocol: <https://gpsd.gitlab.io/gpsd/gpsd_json.html>. The client sends
//! `?WATCH={"enable":true,"json":true}`, then reads newline-delimited JSON. Only
//! `TPV` (position, speed, track, time) and `SKY` (HDOP, satellites) are used.
//!
//! A TPV is a valid fix when `mode >= 2`, it carries a time, and it is not a
//! stale (buffered or replayed) report. Staleness is judged with the monotonic
//! clock only, never the wall clock: the Pi has no battery RTC, and a wrong local
//! clock says nothing about the fix. Each connection remembers the offset between
//! GNSS time and the monotonic clock from its first valid TPV; a later TPV whose
//! own offset lags the remembered one by more than [`MAX_TIME_LAG_MS`] is
//! dropped, and one that is ahead moves the remembered offset forward. If every
//! TPV lags for [`REBASE_AFTER_MS`] (the receiver corrected its time backwards,
//! or the first report carried a bad time), the offset is taken anew.

use std::time::Duration;

use async_trait::async_trait;
use carlink_core::config::GpsdConfig;
use carlink_core::nav::GeoPoint;
use carlink_core::services::VehicleDataSource;
use carlink_core::shutdown::Shutdown;
use carlink_core::time::Stamp;
use carlink_core::vehicle::{DataSource, FixQuality, GeoFix, VehicleReading, VehicleSample};
use carlink_core::{ServiceError, ServiceResult};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use crate::VehicleError;
use crate::nmea::days_from_civil;

/// Maximum accepted line length; longer lines are dropped.
const MAX_LINE: usize = 16 * 1024;
/// A TPV whose GNSS-minus-monotonic offset lags the connection's by more than
/// this is a stale report, ms.
pub const MAX_TIME_LAG_MS: i64 = 3_000;
/// After this long with only lagging TPVs the connection's offset is taken anew, ms.
pub const REBASE_AFTER_MS: u64 = 10_000;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// Longest wait between reconnect attempts while gpsd is unavailable.
const MAX_BACKOFF: Duration = Duration::from_secs(60);
const WATCH: &[u8] = b"?WATCH={\"enable\":true,\"json\":true}\n";

/// State carried between messages of one connection.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct GpsdState {
    hdop: Option<f32>,
    satellites: Option<u8>,
    /// GNSS time minus the monotonic clock (ms), from the newest TPV accepted on
    /// this connection.
    time_offset_ms: Option<i64>,
    /// Monotonic ms at which the current run of lagging TPVs began.
    lagging_since_ms: Option<u64>,
}

impl GpsdState {
    /// Whether a TPV with GNSS time `time_ms` received at monotonic `mono_ms` is
    /// current. Updates the remembered offset; see the module documentation.
    fn accept_time(&mut self, time_ms: u64, mono_ms: u64) -> bool {
        let (Ok(time), Ok(mono)) = (i64::try_from(time_ms), i64::try_from(mono_ms)) else {
            return false;
        };
        let offset = time.saturating_sub(mono);
        let Some(stored) = self.time_offset_ms else {
            self.time_offset_ms = Some(offset);
            return true;
        };
        let lag = stored.saturating_sub(offset);
        if lag <= MAX_TIME_LAG_MS {
            if offset > stored {
                self.time_offset_ms = Some(offset);
            }
            self.lagging_since_ms = None;
            return true;
        }
        let since = *self.lagging_since_ms.get_or_insert(mono_ms);
        if mono_ms.saturating_sub(since) >= REBASE_AFTER_MS {
            debug!(
                lag_ms = lag,
                "gpsd time offset taken anew after persistent lag"
            );
            self.time_offset_ms = Some(offset);
            self.lagging_since_ms = None;
            return true;
        }
        debug!(
            gps_ms = time_ms,
            lag_ms = lag,
            "gpsd fix rejected: stale report (lags the newest GNSS time seen)"
        );
        false
    }
}

/// Converts one gpsd JSON line into samples. Unknown classes give an empty list.
pub fn parse_line(
    line: &str,
    now: Stamp,
    state: &mut GpsdState,
) -> Result<Vec<VehicleSample>, VehicleError> {
    let value: Value = serde_json::from_str(line)
        .map_err(|e| VehicleError::Gpsd(format!("malformed JSON: {e}")))?;
    match value.get("class").and_then(Value::as_str) {
        Some("SKY") => {
            // gpsd splits SKY over several messages: one carries only the DOPs,
            // another only the satellites. Update each value only when present.
            if let Some(h) = value
                .get("hdop")
                .and_then(Value::as_f64)
                .filter(|v| v.is_finite())
            {
                state.hdop = Some(h as f32);
            }
            if let Some(n) = value
                .get("uSat")
                .and_then(Value::as_u64)
                .and_then(|n| u8::try_from(n).ok())
            {
                state.satellites = Some(n);
            } else if let Some(sats) = value.get("satellites").and_then(Value::as_array) {
                let used = sats
                    .iter()
                    .filter(|s| s.get("used").and_then(Value::as_bool) == Some(true))
                    .count();
                state.satellites = Some(u8::try_from(used).unwrap_or(u8::MAX));
            }
            Ok(Vec::new())
        }
        Some("TPV") => Ok(tpv(&value, now, state)),
        _ => Ok(Vec::new()),
    }
}

fn tpv(v: &Value, now: Stamp, state: &mut GpsdState) -> Vec<VehicleSample> {
    let mut out = Vec::new();
    let mode = v.get("mode").and_then(Value::as_u64).unwrap_or(0);
    if mode < 2 {
        return out;
    }
    let time_ms = v.get("time").and_then(Value::as_str).and_then(parse_iso_ms);
    let Some(time_ms) = time_ms else {
        return out;
    };
    // A stale report gives nothing, not even its time: the hub would take that
    // time as current. The local wall clock plays no part in this decision.
    if !state.accept_time(time_ms, now.mono_ms) {
        return out;
    }
    // The GNSS time comes first, so a receiver can correct a wrong boot clock.
    // The hub decides whether to step the clock from it.
    out.push(VehicleSample::UtcUnixMs(time_ms));
    let lat = v.get("lat").and_then(Value::as_f64);
    let lon = v.get("lon").and_then(Value::as_f64);
    if let (Some(lat), Some(lon)) = (lat, lon) {
        let point = GeoPoint::new(lat, lon);
        if point.is_valid() {
            let mut fix = GeoFix::new(point, FixQuality::Gps);
            fix.altitude_m = v
                .get("altMSL")
                .and_then(Value::as_f64)
                .filter(|a| a.is_finite())
                .map(|a| a as f32);
            fix.accuracy_m = v
                .get("eph")
                .and_then(Value::as_f64)
                .filter(|e| e.is_finite() && *e >= 0.0)
                .map(|e| e as f32);
            fix.hdop = state.hdop;
            fix.satellites = state.satellites;
            out.push(VehicleSample::Position(fix));
        }
    }
    if let Some(speed) = v.get("speed").and_then(Value::as_f64)
        && speed.is_finite()
    {
        out.push(VehicleSample::SpeedMps(speed.max(0.0) as f32));
    }
    if let Some(track) = v.get("track").and_then(Value::as_f64)
        && track.is_finite()
    {
        out.push(VehicleSample::HeadingDeg(track as f32));
    }
    out
}

/// `YYYY-MM-DDTHH:MM:SS[.sss]Z` to Unix milliseconds.
pub fn parse_iso_ms(text: &str) -> Option<u64> {
    let b = text.as_bytes();
    if b.len() < 20
        || b[4] != b'-'
        || b[7] != b'-'
        || b[10] != b'T'
        || b[13] != b':'
        || b[16] != b':'
    {
        return None;
    }
    let year: i64 = text.get(0..4)?.parse().ok()?;
    let month: u32 = text.get(5..7)?.parse().ok()?;
    let day: u32 = text.get(8..10)?.parse().ok()?;
    let hour: u64 = text.get(11..13)?.parse().ok()?;
    let minute: u64 = text.get(14..16)?.parse().ok()?;
    let second: u64 = text.get(17..19)?.parse().ok()?;
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour > 23
        || minute > 59
        || second > 60
    {
        return None;
    }
    let mut ms = 0u64;
    let rest = &text[19..];
    if let Some(frac) = rest.strip_prefix('.') {
        let digits: String = frac
            .chars()
            .take_while(char::is_ascii_digit)
            .take(3)
            .collect();
        if digits.is_empty() {
            return None;
        }
        let padded = format!("{digits:0<3}");
        ms = padded.parse().ok()?;
    }
    let days = u64::try_from(days_from_civil(year, month, day)).ok()?;
    Some(days * 86_400_000 + (hour * 3600 + minute * 60 + second) * 1000 + ms)
}

/// gpsd TCP client as a [`VehicleDataSource`].
#[derive(Debug, Clone)]
pub struct GpsdSource {
    cfg: GpsdConfig,
}

impl GpsdSource {
    /// Builds the client; nothing connects until [`VehicleDataSource::run`].
    pub fn new(cfg: GpsdConfig) -> Self {
        Self { cfg }
    }
}

#[async_trait]
impl VehicleDataSource for GpsdSource {
    fn id(&self) -> DataSource {
        DataSource::Gpsd
    }

    async fn run(
        &self,
        sink: mpsc::Sender<VehicleReading>,
        shutdown: Shutdown,
    ) -> ServiceResult<()> {
        if !self.cfg.enabled {
            return Err(ServiceError::not_supported("vehicle.gpsd.enabled is false"));
        }
        let mut shutdown = shutdown;
        let base = Duration::from_secs(u64::from(self.cfg.reconnect_s.max(1))).min(MAX_BACKOFF);
        let mut backoff = base;
        let mut failures: u32 = 0;
        loop {
            if shutdown.is_triggered() || sink.is_closed() {
                return Ok(());
            }
            let mut connected = false;
            // Shutdown also interrupts the connect and a send into a full channel.
            let result = tokio::select! {
                _ = shutdown.wait() => return Ok(()),
                result = session(&self.cfg.addr, &sink, &mut connected) => result,
            };
            if connected {
                // A session that reached gpsd resets the retry schedule.
                failures = 0;
                backoff = base;
            }
            match result {
                Ok(()) => return Ok(()),
                Err(e) => {
                    if failures == 0 {
                        warn!("gpsd session ended: {e}; reconnecting");
                    } else {
                        debug!("gpsd still unavailable (attempt {}): {e}", failures + 1);
                    }
                    failures = failures.saturating_add(1);
                }
            }
            tokio::select! {
                _ = shutdown.wait() => return Ok(()),
                _ = tokio::time::sleep(backoff) => {}
            }
            backoff = backoff.saturating_mul(2).min(MAX_BACKOFF);
        }
    }
}

/// Reads one newline-terminated line into `buf`, never holding more than
/// [`MAX_LINE`] bytes of it. A longer line is discarded up to its newline.
async fn read_bounded_line(
    reader: &mut BufReader<TcpStream>,
    buf: &mut Vec<u8>,
) -> std::io::Result<LineRead> {
    buf.clear();
    let mut too_long = false;
    loop {
        let (consumed, done) = {
            let available = reader.fill_buf().await?;
            if available.is_empty() {
                return Ok(LineRead::Eof);
            }
            match available.iter().position(|b| *b == b'\n') {
                Some(i) => {
                    if !too_long {
                        if buf.len() + i > MAX_LINE {
                            too_long = true;
                            buf.clear();
                        } else {
                            buf.extend_from_slice(&available[..i]);
                        }
                    }
                    (i + 1, true)
                }
                None => {
                    if !too_long {
                        if buf.len() + available.len() > MAX_LINE {
                            too_long = true;
                            buf.clear();
                        } else {
                            buf.extend_from_slice(available);
                        }
                    }
                    (available.len(), false)
                }
            }
        };
        reader.consume(consumed);
        if done {
            return Ok(if too_long {
                LineRead::TooLong
            } else {
                LineRead::Line
            });
        }
    }
}

/// Outcome of [`read_bounded_line`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LineRead {
    /// A complete line is in the buffer.
    Line,
    /// A line longer than [`MAX_LINE`] was discarded.
    TooLong,
    /// The peer closed the connection.
    Eof,
}

/// One gpsd connection. `Ok` means that nobody takes the readings any more.
async fn session(
    addr: &str,
    sink: &mpsc::Sender<VehicleReading>,
    connected: &mut bool,
) -> Result<(), VehicleError> {
    let stream = tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(addr))
        .await
        .map_err(|_| VehicleError::Gpsd(format!("connect to {addr} timed out")))?
        .map_err(|e| VehicleError::Io {
            context: format!("connect to gpsd {addr}"),
            source: e,
        })?;
    let mut stream = BufReader::new(stream);
    stream
        .get_mut()
        .write_all(WATCH)
        .await
        .map_err(|e| VehicleError::Io {
            context: "gpsd WATCH".into(),
            source: e,
        })?;
    *connected = true;
    info!("gpsd connected at {addr}");

    let mut state = GpsdState::default();
    let mut line: Vec<u8> = Vec::with_capacity(512);
    loop {
        let read = read_bounded_line(&mut stream, &mut line)
            .await
            .map_err(|e| VehicleError::Io {
                context: "gpsd read".into(),
                source: e,
            })?;
        match read {
            LineRead::Eof => return Err(VehicleError::Gpsd("connection closed".into())),
            LineRead::TooLong => {
                debug!("gpsd line longer than {MAX_LINE} bytes dropped");
                continue;
            }
            LineRead::Line => {}
        }
        let text = match std::str::from_utf8(&line) {
            Ok(text) => text.trim_end(),
            Err(_) => {
                debug!("gpsd line is not UTF-8; dropped");
                continue;
            }
        };
        let now = Stamp::now();
        match parse_line(text, now, &mut state) {
            Ok(samples) => {
                for sample in samples {
                    let reading = VehicleReading {
                        source: DataSource::Gpsd,
                        at: now,
                        sample,
                    };
                    if sink.send(reading).await.is_err() {
                        return Ok(());
                    }
                }
            }
            Err(e) => debug!("{e}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TIME: &str = "2026-12-23T12:00:00.000Z";

    fn now_for(text: &str) -> Stamp {
        Stamp::new(1, parse_iso_ms(text).unwrap())
    }

    #[test]
    fn iso_time() {
        // 2000-01-01T00:00:00Z
        assert_eq!(parse_iso_ms("2000-01-01T00:00:00Z"), Some(946_684_800_000));
        assert_eq!(
            parse_iso_ms("2000-01-01T00:00:00.250Z"),
            Some(946_684_800_250)
        );
        assert_eq!(
            parse_iso_ms("2000-01-01T00:00:00.2Z"),
            Some(946_684_800_200)
        );
        assert_eq!(parse_iso_ms("2000-01-01"), None);
        assert_eq!(parse_iso_ms("2000-13-01T00:00:00Z"), None);
        assert_eq!(parse_iso_ms("2000-01-01T00:00:00.Z"), None);
    }

    #[test]
    fn tpv_with_fix_yields_position_speed_heading_and_time() {
        let line = format!(
            r#"{{"class":"TPV","device":"/dev/ttyACM0","mode":3,"time":"{TIME}","lat":30.2672,"lon":-97.7431,"altMSL":149.5,"speed":12.5,"track":90.0,"eph":3.5}}"#
        );
        let mut state = GpsdState::default();
        let samples = parse_line(&line, now_for(TIME), &mut state).unwrap();
        assert!(samples.contains(&VehicleSample::SpeedMps(12.5)));
        assert!(samples.contains(&VehicleSample::HeadingDeg(90.0)));
        assert!(samples.contains(&VehicleSample::UtcUnixMs(parse_iso_ms(TIME).unwrap())));
        let pos = samples
            .iter()
            .find_map(|s| match s {
                VehicleSample::Position(f) => Some(*f),
                _ => None,
            })
            .expect("position");
        assert_eq!(pos.altitude_m, Some(149.5));
        assert_eq!(pos.accuracy_m, Some(3.5));
        assert_eq!(pos.quality, FixQuality::Gps);
    }

    /// A TPV with a fix, `secs` seconds after 12:00:00.
    fn tpv_at(secs: u64) -> String {
        format!(
            r#"{{"class":"TPV","mode":3,"time":"2026-12-23T12:00:{secs:02}.000Z","lat":30.0,"lon":-97.0,"speed":1.0}}"#
        )
    }

    fn base_ms() -> u64 {
        parse_iso_ms(TIME).unwrap()
    }

    #[test]
    fn tpv_without_fix_or_time_is_ignored() {
        let mut state = GpsdState::default();
        let no_fix =
            format!(r#"{{"class":"TPV","mode":1,"time":"{TIME}","lat":30.0,"lon":-97.0}}"#);
        assert!(
            parse_line(&no_fix, now_for(TIME), &mut state)
                .unwrap()
                .is_empty()
        );
        let no_time = r#"{"class":"TPV","mode":3,"lat":30.0,"lon":-97.0}"#;
        assert!(
            parse_line(no_time, now_for(TIME), &mut state)
                .unwrap()
                .is_empty()
        );
        // neither of them set the connection's time offset
        assert_eq!(state.time_offset_ms, None);
    }

    #[test]
    fn stale_tpv_is_detected_with_the_monotonic_clock() {
        let mut state = GpsdState::default();
        // first TPV of the connection: time 12:00:00 at monotonic 1000
        let first = parse_line(&tpv_at(0), Stamp::new(1_000, 0), &mut state).unwrap();
        assert_eq!(first[0], VehicleSample::UtcUnixMs(base_ms()));
        assert!(first.len() > 1);
        // the same GNSS time 3000 ms later is still within the limit
        let early = Stamp::new(4_000, 0);
        assert!(parse_line(&tpv_at(0), early, &mut state).unwrap().len() > 1);
        // 3001 ms later it is a stale report: nothing is produced, not even time
        let late = Stamp::new(4_001, 0);
        assert!(parse_line(&tpv_at(0), late, &mut state).unwrap().is_empty());
        // a current report right after it is accepted again
        let ok = parse_line(&tpv_at(4), Stamp::new(5_000, 0), &mut state).unwrap();
        assert_eq!(ok[0], VehicleSample::UtcUnixMs(base_ms() + 4_000));
        assert!(ok.contains(&VehicleSample::SpeedMps(1.0)));
    }

    #[test]
    fn a_wrong_local_clock_does_not_suppress_fixes() {
        // local unix time is 10 s ahead of GNSS, then 10 s behind, then 1970
        for wrong in [base_ms() + 10_000, base_ms() - 10_000, 0] {
            let mut state = GpsdState::default();
            for i in 0..5u64 {
                let now = Stamp::new(50_000 + i * 1_000, wrong + i * 1_000);
                let samples = parse_line(&tpv_at(i), now, &mut state).unwrap();
                assert_eq!(
                    samples[0],
                    VehicleSample::UtcUnixMs(base_ms() + i * 1_000),
                    "local clock {wrong}, report {i}"
                );
                assert!(
                    samples
                        .iter()
                        .any(|s| matches!(s, VehicleSample::Position(_)))
                );
                assert!(samples.contains(&VehicleSample::SpeedMps(1.0)));
            }
        }
    }

    #[test]
    fn a_newer_tpv_moves_the_offset_forward() {
        let mut state = GpsdState::default();
        // the first report of the connection was a buffered one, 5 s old
        assert!(
            !parse_line(&tpv_at(0), Stamp::new(6_000, 0), &mut state)
                .unwrap()
                .is_empty()
        );
        // the live report is ahead of it: accepted, and it becomes the reference
        assert!(
            !parse_line(&tpv_at(6), Stamp::new(7_000, 0), &mut state)
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            state.time_offset_ms,
            Some(i64::try_from(base_ms()).unwrap() + 6_000 - 7_000)
        );
        // another buffered one (4 s behind the live stream) is now rejected
        assert!(
            parse_line(&tpv_at(3), Stamp::new(8_000, 0), &mut state)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn persistent_lag_takes_the_offset_anew() {
        let mut state = GpsdState::default();
        // a bad first time, one minute in the future of the real stream
        assert!(
            !parse_line(&tpv_at(59), Stamp::new(1_000, 0), &mut state)
                .unwrap()
                .is_empty()
        );
        // the real stream lags it; it is rejected for ten seconds ...
        for i in 0..10u64 {
            let now = Stamp::new(2_000 + i * 1_000, 0);
            assert!(
                parse_line(&tpv_at(i), now, &mut state).unwrap().is_empty(),
                "report {i}"
            );
        }
        // ... and then becomes the reference
        let now = Stamp::new(12_000, 0);
        assert!(!parse_line(&tpv_at(10), now, &mut state).unwrap().is_empty());
        let now = Stamp::new(13_000, 0);
        assert!(!parse_line(&tpv_at(11), now, &mut state).unwrap().is_empty());
        assert_eq!(state.lagging_since_ms, None);
    }

    #[test]
    fn sky_messages_update_only_the_values_they_carry() {
        let mut state = GpsdState::default();
        parse_line(r#"{"class":"SKY","hdop":1.2}"#, now_for(TIME), &mut state).unwrap();
        parse_line(
            r#"{"class":"SKY","satellites":[{"used":true},{"used":false},{"used":true}]}"#,
            now_for(TIME),
            &mut state,
        )
        .unwrap();
        assert_eq!(state.hdop, Some(1.2));
        assert_eq!(state.satellites, Some(2));
        // a DOP-only message does not erase the satellite count
        parse_line(r#"{"class":"SKY","gdop":2.0}"#, now_for(TIME), &mut state).unwrap();
        assert_eq!(state.hdop, Some(1.2));
        assert_eq!(state.satellites, Some(2));
    }

    #[tokio::test]
    async fn bounded_reader_discards_oversized_lines_and_keeps_the_next_one() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let writer = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let huge = vec![b'x'; MAX_LINE * 2];
            sock.write_all(&huge).await.unwrap();
            sock.write_all(b"\nshort\npartial").await.unwrap();
            sock.shutdown().await.unwrap();
        });
        let mut reader = BufReader::new(TcpStream::connect(addr).await.unwrap());
        let mut buf = Vec::new();
        assert_eq!(
            read_bounded_line(&mut reader, &mut buf).await.unwrap(),
            LineRead::TooLong
        );
        assert_eq!(
            read_bounded_line(&mut reader, &mut buf).await.unwrap(),
            LineRead::Line
        );
        assert_eq!(buf, b"short");
        assert_eq!(
            read_bounded_line(&mut reader, &mut buf).await.unwrap(),
            LineRead::Eof
        );
        writer.await.unwrap();
    }

    #[test]
    fn sky_feeds_hdop_and_satellites_into_next_fix() {
        let mut state = GpsdState::default();
        parse_line(
            r#"{"class":"SKY","hdop":1.2,"uSat":9,"nSat":12}"#,
            now_for(TIME),
            &mut state,
        )
        .unwrap();
        let line = format!(r#"{{"class":"TPV","mode":2,"time":"{TIME}","lat":30.0,"lon":-97.0}}"#);
        let samples = parse_line(&line, now_for(TIME), &mut state).unwrap();
        let VehicleSample::Position(fix) = samples
            .into_iter()
            .find(|s| matches!(s, VehicleSample::Position(_)))
            .unwrap()
        else {
            panic!()
        };
        assert_eq!(fix.hdop, Some(1.2));
        assert_eq!(fix.satellites, Some(9));
    }

    #[test]
    fn negative_speed_is_clamped_and_unknown_classes_are_empty() {
        let mut state = GpsdState::default();
        let line = format!(r#"{{"class":"TPV","mode":2,"time":"{TIME}","speed":-0.4}}"#);
        let samples = parse_line(&line, now_for(TIME), &mut state).unwrap();
        assert!(samples.contains(&VehicleSample::SpeedMps(0.0)));
        assert!(
            parse_line(
                r#"{"class":"VERSION","release":"3.25"}"#,
                now_for(TIME),
                &mut state
            )
            .unwrap()
            .is_empty()
        );
    }

    #[test]
    fn malformed_json_is_an_error_not_a_panic() {
        let mut state = GpsdState::default();
        assert!(matches!(
            parse_line("{not json", now_for(TIME), &mut state),
            Err(VehicleError::Gpsd(_))
        ));
        assert!(
            parse_line("[]", now_for(TIME), &mut state)
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn disabled_source_refuses_to_run() {
        let src = GpsdSource::new(GpsdConfig {
            enabled: false,
            ..GpsdConfig::default()
        });
        let (_handle, shutdown) = carlink_core::ShutdownHandle::new();
        let (sink, _rx2) = mpsc::channel(1);
        assert!(src.run(sink, shutdown).await.is_err());
    }

    #[tokio::test]
    async fn reads_lines_from_a_fake_gpsd() {
        use tokio::io::AsyncReadExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let fake = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut got = vec![0u8; WATCH.len()];
            sock.read_exact(&mut got).await.unwrap();
            assert_eq!(got, WATCH);
            let line = format!(
                "{{\"class\":\"TPV\",\"mode\":3,\"time\":\"{}\",\"lat\":30.0,\"lon\":-97.0,\"speed\":4.0}}\n",
                crate::gpsd::tests::live_time()
            );
            sock.write_all(line.as_bytes()).await.unwrap();
            sock.write_all(b"garbage\n").await.unwrap();
            // keep the connection open until the client goes away
            let _ = sock.read(&mut [0u8; 1]).await;
        });
        let src = GpsdSource::new(GpsdConfig {
            enabled: true,
            addr,
            reconnect_s: 1,
        });
        let (sink, mut rx) = mpsc::channel(16);
        let (handle, shutdown) = carlink_core::ShutdownHandle::new();
        let task = tokio::spawn(async move { src.run(sink, shutdown).await });
        let mut got_speed = false;
        for _ in 0..4 {
            match tokio::time::timeout(Duration::from_secs(5), rx.recv()).await {
                Ok(Some(r)) => {
                    if r.sample == VehicleSample::SpeedMps(4.0) {
                        got_speed = true;
                        break;
                    }
                }
                _ => break,
            }
        }
        assert!(got_speed, "no speed reading from fake gpsd");
        handle.trigger();
        task.await.unwrap().unwrap();
        fake.abort();
    }

    #[tokio::test]
    async fn shutdown_interrupts_a_send_into_a_full_channel() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let fake = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let line = format!(
                "{{\"class\":\"TPV\",\"mode\":3,\"time\":\"{}\",\"lat\":30.0,\"lon\":-97.0,\"speed\":4.0}}\n",
                live_time()
            );
            sock.write_all(line.as_bytes()).await.unwrap();
            std::future::pending::<()>().await;
        });
        let src = GpsdSource::new(GpsdConfig {
            enabled: true,
            addr,
            reconnect_s: 1,
        });
        // One slot for three samples, and nobody reads.
        let (sink, rx) = mpsc::channel(1);
        let (handle, shutdown) = carlink_core::ShutdownHandle::new();
        let task = tokio::spawn(async move { src.run(sink, shutdown).await });
        tokio::time::timeout(Duration::from_secs(5), async {
            while rx.is_empty() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("no reading arrived");
        handle.trigger();
        tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .expect("shutdown must not wait for the reader")
            .unwrap()
            .unwrap();
        fake.abort();
    }

    pub(crate) fn live_time() -> String {
        let ms = carlink_core::time::unix_ms();
        let secs = ms / 1000;
        let (days, rem) = (secs / 86_400, secs % 86_400);
        // days to civil date, inverse of days_from_civil (Hinnant)
        let z = days as i64 + 719_468;
        let era = z.div_euclid(146_097);
        let doe = z - era * 146_097;
        let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let d = doy - (153 * mp + 2) / 5 + 1;
        let m = if mp < 10 { mp + 3 } else { mp - 9 };
        let y = yoe + era * 400 + i64::from(m <= 2);
        format!(
            "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
            rem / 3600,
            (rem % 3600) / 60,
            rem % 60
        )
    }
}
