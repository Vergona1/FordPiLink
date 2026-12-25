//! Vehicle data fusion: iAP2 location and status, ELM327 OBD-II, gpsd; fuel range estimates.
//!
//! [`VehicleHub`] is the single entry point the daemon uses. It:
//!
//! * parses the car's NMEA (iAP2 `LocationInformation`) and converts the iAP2
//!   `VehicleStatusUpdate` into [`VehicleReading`]s, and merges everything into the
//!   [`VehicleBus`] with the per-field source ranking of `carlink-core`;
//! * puts the sentences of one car report back together and publishes them on the
//!   bus as one [`Epoch`] (see [`epoch`]);
//! * forwards the car's raw NMEA into a FIFO for gpsd (optional);
//! * runs the configured own-I/O sources ([`obd::ObdSource`], [`gpsd::GpsdSource`]);
//! * once a second, keeps the car's status values fresh while the link is up,
//!   publishes the derived fuel range when the car does not report one, emits
//!   low-range toasts on their edges, and (Linux, optional) steps the clock from
//!   GNSS time once two readings agree.
//!
//! [`summary`] renders the state as compact, unit-converted JSON for the assistant
//! and the status endpoint. Nothing here panics on unexpected car input: bad
//! checksums, oversized or malformed frames are counted and dropped.

pub mod clock;
pub mod epoch;
#[cfg(target_os = "linux")]
pub mod fifo;
pub mod gpsd;
pub mod iap2;
pub mod nmea;
pub mod obd;
pub mod range;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use carlink_core::EventBus;
use carlink_core::config::{Config, Units};
use carlink_core::event::ToastLevel;
use carlink_core::services::VehicleDataSource;
use carlink_core::shutdown::Shutdown;
use carlink_core::time::{Stamp, mono_ms};
use carlink_core::vehicle::{
    DataSource, Epoch, FixQuality, Iap2VehicleStatus, MotionState, Sourced, VehicleBus,
    VehicleReading, VehicleSample, VehicleState,
};
use serde::Serialize;
use serde_json::{Map, Value, json};
use tokio::sync::{Notify, mpsc};
use tokio::task::JoinSet;
use tracing::{debug, info, warn};

use crate::clock::{GateVerdict, StepGate};
use crate::epoch::Reports;
use crate::iap2::{DropReason, Dropped, StatusConversion, StatusField};
use crate::range::{LowRangeMonitor, RangeEstimator, needs_fuel_within};

/// Capacity of the reading channel between the sources and the hub.
const READING_CHANNEL: usize = 256;
/// Capacity of the raw NMEA channel towards the FIFO writer.
const FIFO_CHANNEL: usize = 256;
/// How often the derived values are recomputed.
const DERIVE_EVERY: Duration = Duration::from_secs(1);
/// Longest sentence kept in first-contact logs.
const LOG_EXCERPT: usize = 160;
/// Longest NMEA sentence accepted. The FIFO relies on writes below `PIPE_BUF`.
const MAX_SENTENCE: usize = 256;
/// Longest NMEA address (`GPGGA`, `PASCD`, ...) that is logged on first contact.
const MAX_ADDRESS: usize = 8;
/// Cap of the first-contact and change-log maps; car-controlled keys stay bounded.
const MAX_SEEN: usize = 64;
/// A GGA fix, HDT heading or PASCD speed this recent suppresses the RMC copy of
/// the same value.
const PREFER_GGA_MS: u64 = 3_000;
/// Bytes of an unmapped iAP2 status parameter that are kept and logged.
const STATUS_LOG_BYTES: usize = 32;
/// Changes of one unmapped status parameter, or of the mapped ones together,
/// logged at info; later ones at debug.
const STATUS_CHANGE_INFO_LOGS: u8 = 8;
/// Marks "never" in the monotonic stamps of [`Inner`].
const NEVER: u64 = u64::MAX;
/// Time the sources get to finish after shutdown.
const SOURCE_GRACE: Duration = Duration::from_secs(2);

/// Errors of this crate.
#[derive(Debug, thiserror::Error)]
pub enum VehicleError {
    /// File, device or socket I/O.
    #[error("I/O error on {context}: {source}")]
    Io {
        /// What was being done.
        context: String,
        /// The underlying error.
        #[source]
        source: std::io::Error,
    },
    /// A bad NMEA frame (no delimiters, checksum, field).
    #[error("NMEA: {0}")]
    Nmea(String),
    /// ELM327 or OBD-II protocol failure.
    #[error("OBD-II: {0}")]
    Obd(String),
    /// gpsd protocol or connection failure.
    #[error("gpsd: {0}")]
    Gpsd(String),
    /// Bad configuration or table.
    #[error("configuration: {0}")]
    Config(String),
}

/// Counters of the NMEA frames the hub has seen.
#[derive(Debug, Default)]
struct Counters {
    nmea_ok: AtomicU64,
    nmea_bad: AtomicU64,
    status_updates: AtomicU64,
}

/// A snapshot of the counters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct HubStats {
    /// NMEA sentences with a good checksum.
    pub nmea_ok: u64,
    /// NMEA sentences rejected (bad frame, checksum or length).
    pub nmea_bad: u64,
    /// iAP2 vehicle-status updates received.
    pub status_updates: u64,
}

struct Inner {
    cfg: Arc<Config>,
    bus: VehicleBus,
    events: EventBus,
    counters: Counters,
    range: Mutex<RangeEstimator>,
    low_range: Mutex<LowRangeMonitor>,
    /// NMEA address kinds seen, for first-contact logging. Capped.
    seen_nmea: Mutex<BTreeSet<String>>,
    /// What each unmapped iAP2 status parameter last carried. Capped.
    seen_status: Mutex<BTreeMap<u16, SeenParam>>,
    /// The converted car status, re-applied each tick while the link is up.
    last_status: Mutex<Vec<VehicleSample>>,
    /// The car's own low-range flag at the last derive, for its rising edge.
    car_warning: Mutex<bool>,
    /// The raw mapped values last received, for the first-contact and change log.
    seen_mapped: Mutex<Option<SeenMapped>>,
    /// Dropped mapped values already logged at warn. Bounded by the two enums.
    seen_dropped: Mutex<BTreeSet<(StatusField, DropReason)>>,
    /// Set once kept status extras were discarded for the [`MAX_SEEN`] cap.
    status_truncated: AtomicBool,
    /// Monotonic ms of the last GGA position, HDT heading and PASCD speed.
    last_gga_ms: AtomicU64,
    last_hdt_ms: AtomicU64,
    last_pascd_speed_ms: AtomicU64,
    /// The position reports being put together.
    reports: Mutex<Reports>,
    /// Woken while a report is open, so that one without its end is not kept.
    report_open: Notify,
    fifo_tx: Option<mpsc::Sender<String>>,
    fifo_rx: Mutex<Option<mpsc::Receiver<String>>>,
}

/// The remembered part of one unmapped iAP2 status parameter: enough to notice
/// a change and to log it, never the car's whole byte string.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SeenParam {
    /// The first [`STATUS_LOG_BYTES`] bytes.
    head: Vec<u8>,
    /// Full length of the parameter.
    len: usize,
    /// Changes logged at info so far (saturating).
    changes: u8,
}

/// The last raw value of each mapped iAP2 status parameter. An update may carry
/// only some of them; an absent one keeps its last value.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct RawMapped {
    range: Option<u16>,
    outside_temperature: Option<i16>,
    inside_temperature: Option<i16>,
    range_warning: Option<bool>,
}

impl RawMapped {
    /// These values updated with what `status` carries.
    fn updated(self, status: &Iap2VehicleStatus) -> Self {
        Self {
            range: status.range.or(self.range),
            outside_temperature: status.outside_temperature.or(self.outside_temperature),
            inside_temperature: status.inside_temperature.or(self.inside_temperature),
            range_warning: status.range_warning.or(self.range_warning),
        }
    }

    /// How many of the parameters have been seen.
    fn known(self) -> usize {
        [
            self.range.is_some(),
            self.outside_temperature.is_some(),
            self.inside_temperature.is_some(),
            self.range_warning.is_some(),
        ]
        .into_iter()
        .filter(|seen| *seen)
        .count()
    }
}

/// [`RawMapped`] with its change count.
#[derive(Debug, Clone, Copy)]
struct SeenMapped {
    raw: RawMapped,
    /// Changes logged at info so far (saturating).
    changes: u8,
}

/// The vehicle hub. Cheap to clone; all clones share the same state.
#[derive(Clone)]
pub struct VehicleHub {
    inner: Arc<Inner>,
}

impl fmt::Debug for VehicleHub {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VehicleHub").finish_non_exhaustive()
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn excerpt(text: &str) -> String {
    text.chars().take(LOG_EXCERPT).collect()
}

/// Whether a monotonic stamp in `slot` is at most [`PREFER_GGA_MS`] old.
fn recent(slot: &AtomicU64, now: u64) -> bool {
    let at = slot.load(Ordering::Relaxed);
    at != NEVER && now.saturating_sub(at) <= PREFER_GGA_MS
}

/// Two samples fill the same slot: the same variant, or the same `Extra` name.
fn same_slot(a: &VehicleSample, b: &VehicleSample) -> bool {
    match (a, b) {
        (VehicleSample::Extra { name: x, .. }, VehicleSample::Extra { name: y, .. }) => x == y,
        _ => std::mem::discriminant(a) == std::mem::discriminant(b),
    }
}

impl VehicleHub {
    /// Builds the hub. Nothing runs until [`VehicleHub::run`].
    pub fn new(cfg: Arc<Config>, bus: VehicleBus, events: EventBus) -> Self {
        let fifo_path_set = cfg
            .vehicle
            .nmea_fifo
            .as_ref()
            .is_some_and(|p| !p.as_os_str().is_empty());
        let (fifo_tx, fifo_rx) = if fifo_path_set && cfg!(target_os = "linux") {
            let (tx, rx) = mpsc::channel(FIFO_CHANNEL);
            (Some(tx), Some(rx))
        } else {
            (None, None)
        };
        let stale_after_ms = cfg.vehicle.stale_after_ms;
        Self {
            inner: Arc::new(Inner {
                cfg,
                bus,
                events,
                counters: Counters::default(),
                range: Mutex::new(RangeEstimator::new()),
                low_range: Mutex::new(LowRangeMonitor::default()),
                seen_nmea: Mutex::new(BTreeSet::new()),
                seen_status: Mutex::new(BTreeMap::new()),
                last_status: Mutex::new(Vec::new()),
                car_warning: Mutex::new(false),
                seen_mapped: Mutex::new(None),
                seen_dropped: Mutex::new(BTreeSet::new()),
                status_truncated: AtomicBool::new(false),
                last_gga_ms: AtomicU64::new(NEVER),
                last_hdt_ms: AtomicU64::new(NEVER),
                last_pascd_speed_ms: AtomicU64::new(NEVER),
                reports: Mutex::new(Reports::new(stale_after_ms)),
                report_open: Notify::new(),
                fifo_tx,
                fifo_rx: Mutex::new(fifo_rx),
            }),
        }
    }

    /// Current counters.
    pub fn stats(&self) -> HubStats {
        let c = &self.inner.counters;
        HubStats {
            nmea_ok: c.nmea_ok.load(Ordering::Relaxed),
            nmea_bad: c.nmea_bad.load(Ordering::Relaxed),
            status_updates: c.status_updates.load(Ordering::Relaxed),
        }
    }

    /// One NMEA feed from the car or any other source. The text may hold several
    /// sentences separated by CR or LF; each is checked and counted on its own.
    /// Bad checksums and oversized sentences are counted and dropped. Sentences
    /// from the car (`Iap2Location`) are also forwarded to the gpsd FIFO when one
    /// is configured.
    pub fn ingest_nmea(&self, text: &str, source: DataSource) {
        for piece in text.split(['\r', '\n']) {
            let piece = piece.trim();
            if !piece.is_empty() {
                self.ingest_one_nmea(piece, source);
            }
        }
    }

    fn ingest_one_nmea(&self, sentence: &str, source: DataSource) {
        let at = Stamp::now();
        if sentence.len() > MAX_SENTENCE {
            self.inner.counters.nmea_bad.fetch_add(1, Ordering::Relaxed);
            debug!(
                len = sentence.len(),
                "NMEA dropped: longer than {MAX_SENTENCE} bytes"
            );
            return;
        }
        let read = match nmea::read(sentence) {
            Ok(read) => read,
            Err(e) => {
                self.inner.counters.nmea_bad.fetch_add(1, Ordering::Relaxed);
                debug!(sentence = excerpt(sentence), "NMEA dropped: {e}");
                return;
            }
        };
        self.inner.counters.nmea_ok.fetch_add(1, Ordering::Relaxed);
        let addr = nmea::address(sentence).unwrap_or("");
        self.note_nmea_address(addr, sentence);
        let mut samples = read.samples.clone();
        self.prefer_gga_and_hdt(addr, &mut samples);
        let readings: Vec<VehicleReading> = samples
            .into_iter()
            .map(|sample| VehicleReading { source, at, sample })
            .collect();
        self.inner.bus.apply_all(&readings);
        self.collect(|reports| reports.sentence(&read, source, at));
        if source == DataSource::Iap2Location
            && let Some(clean) = nmea::canonical(sentence)
        {
            self.forward_nmea(clean);
        }
    }

    /// Lets `step` work on the open reports and publishes the finished ones, under
    /// the lock so that they keep their order.
    fn collect(&self, step: impl FnOnce(&mut Reports) -> Vec<Epoch>) {
        let mut reports = lock(&self.inner.reports);
        for epoch in step(&mut reports) {
            self.inner.bus.publish_epoch(epoch);
        }
        if reports.is_open() {
            self.inner.report_open.notify_one();
        }
    }

    /// Publishes each report whose end does not come. Never returns.
    async fn finish_late_reports(self) {
        loop {
            self.inner.report_open.notified().await;
            tokio::time::sleep(epoch::WAIT).await;
            self.collect(|reports| reports.finish_due(Stamp::now()));
        }
    }

    /// First-contact log of an NMEA address. Only short alphanumeric addresses
    /// are kept, and at most [`MAX_SEEN`] of them.
    fn note_nmea_address(&self, addr: &str, sentence: &str) {
        if addr.is_empty()
            || addr.len() > MAX_ADDRESS
            || !addr.bytes().all(|b| b.is_ascii_alphanumeric())
        {
            return;
        }
        let first = {
            let mut seen = lock(&self.inner.seen_nmea);
            if seen.contains(addr) || seen.len() >= MAX_SEEN {
                false
            } else {
                seen.insert(addr.to_string())
            }
        };
        if first {
            info!(
                kind = addr,
                sentence = excerpt(sentence),
                "first contact: NMEA sentence"
            );
        }
    }

    /// GGA, HDT and PASCD are the preferred position, heading and speed (PASCD
    /// is the car's wheel speed). RMC carries a copy of all three: its position,
    /// course and speed over ground are dropped while a fresher GGA, HDT or PASCD
    /// value exists, so the two families do not alternate.
    fn prefer_gga_and_hdt(&self, addr: &str, samples: &mut Vec<VehicleSample>) {
        let now = mono_ms();
        if addr == "PASCD" {
            if samples
                .iter()
                .any(|s| matches!(s, VehicleSample::SpeedMps(_)))
            {
                self.inner.last_pascd_speed_ms.store(now, Ordering::Relaxed);
            }
            return;
        }
        match addr.get(2..).unwrap_or("") {
            "GGA" => {
                if samples
                    .iter()
                    .any(|s| matches!(s, VehicleSample::Position(_)))
                {
                    self.inner.last_gga_ms.store(now, Ordering::Relaxed);
                }
            }
            "HDT" => {
                if samples
                    .iter()
                    .any(|s| matches!(s, VehicleSample::HeadingDeg(_)))
                {
                    self.inner.last_hdt_ms.store(now, Ordering::Relaxed);
                }
            }
            "RMC" => {
                let gga_recent = recent(&self.inner.last_gga_ms, now);
                let hdt_recent = recent(&self.inner.last_hdt_ms, now);
                let pascd_recent = recent(&self.inner.last_pascd_speed_ms, now);
                samples.retain(|s| match s {
                    VehicleSample::Position(_) => !gga_recent,
                    VehicleSample::HeadingDeg(_) => !hdt_recent,
                    VehicleSample::SpeedMps(_) => !pascd_recent,
                    _ => true,
                });
            }
            _ => {}
        }
    }

    fn forward_nmea(&self, sentence: &str) {
        if let Some(tx) = &self.inner.fifo_tx {
            // Full or closed: drop, never block the car link.
            let _ = tx.try_send(sentence.to_string());
        }
    }

    /// An iAP2 `VehicleStatusUpdate`, converted with the configured units. The
    /// converted values are kept and re-applied each tick until the link is lost.
    pub fn ingest_iap2_status(&self, status: &Iap2VehicleStatus) {
        self.inner
            .counters
            .status_updates
            .fetch_add(1, Ordering::Relaxed);
        self.log_status_params(status);
        let at = Stamp::now();
        let StatusConversion { samples, dropped } =
            iap2::convert_status(status, &self.inner.cfg.vehicle);
        self.log_mapped_status(status, samples.len());
        self.log_dropped_status(&dropped);
        // Only what is kept is published, so the bus holds no more car-chosen
        // names than the kept status does. Applied under the lock, as in
        // `refresh_car_status`, so a concurrent `source_lost` cannot be undone.
        let discarded = {
            let mut last = lock(&self.inner.last_status);
            // The car no longer gives a usable value: stop refreshing the old one.
            last.retain(|kept| !dropped.iter().any(|d| d.field.produces(kept)));
            let discarded = merge_status(&mut last, samples);
            let readings: Vec<VehicleReading> = last
                .iter()
                .map(|sample| VehicleReading {
                    source: DataSource::Iap2VehicleStatus,
                    at,
                    sample: sample.clone(),
                })
                .collect();
            self.inner.bus.apply_all(&readings);
            discarded
        };
        if discarded > 0 && !self.inner.status_truncated.swap(true, Ordering::Relaxed) {
            debug!(
                discarded,
                "iAP2 vehicle status has more than {MAX_SEEN} extra parameters; the rest are not kept"
            );
        }
    }

    /// Logs the raw mapped parameters (range, temperatures, range warning) with
    /// the configured units on first contact, and again when they change:
    /// [`STATUS_CHANGE_INFO_LOGS`] times at info, then at debug. A parameter that
    /// appears for the first time is always logged at info, however often the
    /// others changed before. The units are unconfirmed, so the raw integers are
    /// what the knobs are set from. Returns whether it logged at info.
    fn log_mapped_status(&self, status: &Iap2VehicleStatus, readings: usize) -> bool {
        let vcfg = &self.inner.cfg.vehicle;
        let mut seen = lock(&self.inner.seen_mapped);
        let Some(prev) = seen.as_mut() else {
            info!(
                range = ?status.range,
                outside_temperature = ?status.outside_temperature,
                inside_temperature = ?status.inside_temperature,
                range_warning = ?status.range_warning,
                other = status.other.len(),
                readings,
                iap2_range_unit = ?vcfg.iap2_range_unit,
                iap2_temperature_divisor = vcfg.iap2_temperature_divisor,
                iap2_temperature_unit = ?vcfg.iap2_temperature_unit,
                "first contact: iAP2 vehicle status (raw values)"
            );
            *seen = Some(SeenMapped {
                raw: RawMapped::default().updated(status),
                changes: 0,
            });
            return true;
        };
        let raw = prev.raw.updated(status);
        if raw == prev.raw {
            return false;
        }
        let appeared = raw.known() > prev.raw.known();
        prev.raw = raw;
        let at_info = appeared || prev.changes < STATUS_CHANGE_INFO_LOGS;
        if at_info {
            prev.changes = prev.changes.saturating_add(1).min(STATUS_CHANGE_INFO_LOGS);
            info!(?raw, "iAP2 vehicle status changed (raw values)");
        } else {
            debug!(?raw, "iAP2 vehicle status changed (raw values)");
        }
        at_info
    }

    /// Logs dropped values: at warn the first time a field is dropped for a
    /// reason, at debug afterwards. Returns how many were logged at warn.
    fn log_dropped_status(&self, dropped: &[Dropped]) -> usize {
        let mut seen = lock(&self.inner.seen_dropped);
        let mut warned = 0;
        for d in dropped {
            let (field, reason) = (d.field.as_str(), d.reason.as_str());
            if seen.insert((d.field, d.reason)) {
                warned += 1;
                warn!(
                    field,
                    raw = d.raw,
                    reason,
                    "iAP2 vehicle-status value dropped; check vehicle.iap2_range_unit, \
                     iap2_temperature_divisor and iap2_temperature_unit if it is a real value"
                );
            } else {
                debug!(
                    field,
                    raw = d.raw,
                    reason,
                    "iAP2 vehicle-status value dropped"
                );
            }
        }
        warned
    }

    /// Logs an unmapped status parameter on first contact and whenever its bytes
    /// change. At most [`MAX_SEEN`] ids are tracked, only the first
    /// [`STATUS_LOG_BYTES`] bytes of each are kept and printed, and a parameter
    /// that keeps changing is logged at info [`STATUS_CHANGE_INFO_LOGS`] times,
    /// then at debug.
    fn log_status_params(&self, status: &Iap2VehicleStatus) {
        let mut seen = lock(&self.inner.seen_status);
        for (id, bytes) in &status.other {
            let head = &bytes[..bytes.len().min(STATUS_LOG_BYTES)];
            let len = bytes.len();
            if let Some(prev) = seen.get_mut(id) {
                if prev.len == len && prev.head == head {
                    continue;
                }
                if prev.changes < STATUS_CHANGE_INFO_LOGS {
                    prev.changes += 1;
                    info!(
                        id = format_args!("{id:#06x}"),
                        len,
                        hex = %hex(head),
                        "iAP2 vehicle-status parameter changed"
                    );
                } else {
                    debug!(
                        id = format_args!("{id:#06x}"),
                        len,
                        hex = %hex(head),
                        "iAP2 vehicle-status parameter changed"
                    );
                }
                prev.len = len;
                prev.head.clear();
                prev.head.extend_from_slice(head);
            } else if seen.len() < MAX_SEEN {
                info!(
                    id = format_args!("{id:#06x}"),
                    len,
                    hex = %hex(head),
                    "first contact: unmapped iAP2 vehicle-status parameter"
                );
                seen.insert(
                    *id,
                    SeenParam {
                        head: head.to_vec(),
                        len,
                        changes: 0,
                    },
                );
            }
        }
    }

    /// Any single reading (CarPlay `/info`, tests, replay).
    pub fn ingest(&self, reading: VehicleReading) {
        self.inner.bus.apply(&reading);
    }

    /// The link went away: forget what that source reported. Location and vehicle
    /// status share the iAP2 link, so losing either one forgets both, the kept car
    /// status and the preference for a recent GGA, HDT or PASCD; one call per lost
    /// link is enough.
    pub fn source_lost(&self, source: DataSource) {
        lock(&self.inner.reports).forget(source);
        if matches!(
            source,
            DataSource::Iap2VehicleStatus | DataSource::Iap2Location
        ) {
            lock(&self.inner.last_status).clear();
            *lock(&self.inner.car_warning) = false;
            for stamp in [
                &self.inner.last_gga_ms,
                &self.inner.last_hdt_ms,
                &self.inner.last_pascd_speed_ms,
            ] {
                stamp.store(NEVER, Ordering::Relaxed);
            }
            self.inner.bus.clear_source(DataSource::Iap2Location);
            self.inner.bus.clear_source(DataSource::Iap2VehicleStatus);
        } else {
            self.inner.bus.clear_source(source);
        }
    }

    /// Runs the sources, the derived values and the optional FIFO until shutdown.
    pub async fn run(self, shutdown: Shutdown) -> Result<(), VehicleError> {
        let mut shutdown = shutdown;
        let vcfg = self.inner.cfg.vehicle.clone();
        let (sink, mut readings) = mpsc::channel::<VehicleReading>(READING_CHANNEL);
        let mut tasks: JoinSet<()> = JoinSet::new();

        if vcfg.obd.enabled {
            let src = obd::ObdSource::new(vcfg.obd.clone());
            spawn_source(&mut tasks, src, sink.clone(), shutdown.clone());
        }
        if vcfg.gpsd.enabled {
            let src = gpsd::GpsdSource::new(vcfg.gpsd.clone());
            spawn_source(&mut tasks, src, sink.clone(), shutdown.clone());
        }
        let fifo_rx = lock(&self.inner.fifo_rx).take();
        #[cfg(target_os = "linux")]
        if let (Some(path), Some(rx)) = (vcfg.nmea_fifo.clone(), fifo_rx) {
            tasks.spawn(fifo::run(path, rx, shutdown.clone()));
        }
        #[cfg(not(target_os = "linux"))]
        if fifo_rx.is_some() {
            info!("vehicle.nmea_fifo is ignored on this platform");
        }

        // Aborted when this function returns.
        let mut late_reports = JoinSet::new();
        late_reports.spawn(self.clone().finish_late_reports());

        let mut gate = StepGate::default();
        let mut ticker = tokio::time::interval(DERIVE_EVERY);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut batch: Vec<VehicleReading> = Vec::with_capacity(64);
        // `sink` stays alive so the channel does not close when no source runs.
        loop {
            tokio::select! {
                _ = shutdown.wait() => break,
                n = readings.recv_many(&mut batch, 64) => {
                    if n == 0 {
                        break;
                    }
                    self.inner.bus.apply_all(batch.iter());
                    for reading in &batch {
                        self.collect(|reports| reports.reading(reading));
                    }
                    batch.clear();
                }
                _ = ticker.tick() => {
                    let now = Stamp::now();
                    self.derive(now);
                    // Clock stepping is Linux-only; elsewhere the gate never runs.
                    if cfg!(target_os = "linux")
                        && vcfg.clock_step_threshold_s > 0
                        && !gate.is_done()
                    {
                        self.step_clock_if_needed(now, &mut gate);
                    }
                }
            }
        }
        drop(sink);
        let grace = tokio::time::timeout(SOURCE_GRACE, async {
            while tasks.join_next().await.is_some() {}
        });
        if grace.await.is_err() {
            warn!("vehicle sources did not stop within {SOURCE_GRACE:?}; aborting");
            tasks.abort_all();
        }
        Ok(())
    }

    /// Re-applies the kept car status with a fresh stamp, so values the car sends
    /// on change (range, temperatures, warnings) do not age out between updates.
    fn refresh_car_status(&self, now: Stamp) {
        let last = lock(&self.inner.last_status);
        if last.is_empty() {
            return;
        }
        let readings: Vec<VehicleReading> = last
            .iter()
            .map(|sample| VehicleReading {
                source: DataSource::Iap2VehicleStatus,
                at: now,
                sample: sample.clone(),
            })
            .collect();
        // Applied under the lock: `source_lost` clears the kept status first and the
        // bus second, so a refresh under way cannot undo it.
        self.inner.bus.apply_all(&readings);
        drop(last);
    }

    /// Keeps the car status fresh, publishes the derived range (with a fresh
    /// stamp on every call) when no real source reports one, and emits the
    /// low-range toasts on their edges.
    fn derive(&self, now: Stamp) {
        self.refresh_car_status(now);
        let vcfg = &self.inner.cfg.vehicle;
        let (car_range, estimate, car_warning) = {
            let mut est = lock(&self.inner.range);
            self.inner.bus.read(|state| {
                est.observe(state, now, vcfg.max_age_ms);
                // Only a range from a real source counts as the car's. Our own
                // earlier estimate must not suppress the next one.
                let car = state
                    .range_km
                    .filter(|r| r.source != DataSource::Derived && r.is_fresh(now, vcfg.max_age_ms))
                    .map(|r| r.value);
                let derived = if vcfg.estimate_range {
                    est.estimate(state, now, vcfg).map(|e| e.range_km)
                } else {
                    None
                };
                let warning = state
                    .range_warning
                    .filter(|w| w.is_fresh(now, vcfg.max_age_ms))
                    .is_some_and(|w| w.value);
                (car, derived, warning)
            })
        };
        if car_range.is_none()
            && let Some(range_km) = estimate
        {
            self.inner.bus.apply(&VehicleReading {
                source: DataSource::Derived,
                at: now,
                sample: VehicleSample::RangeKm(range_km),
            });
        }
        let was_warning = std::mem::replace(&mut *lock(&self.inner.car_warning), car_warning);
        if car_warning && !was_warning {
            lock(&self.inner.low_range).force_low();
            self.inner.events.toast(
                ToastLevel::Warning,
                "Low fuel warning from the car".to_string(),
            );
        }
        if let Some(effective) = car_range.or(estimate) {
            let edge = lock(&self.inner.low_range).update(effective, vcfg.low_range_km);
            if edge == Some(true) {
                let imp = matches!(self.inner.cfg.general.units, Units::Imperial);
                let (value, unit) = if imp {
                    (effective * 0.621_371, "miles")
                } else {
                    (effective, "km")
                };
                self.inner.events.toast(
                    ToastLevel::Warning,
                    format!("Fuel range {value:.0} {unit}: fuel stop advised"),
                );
            }
        }
    }

    /// Considers stepping the clock once from a fresh GNSS time. The decision and
    /// the two-tick confirmation are in [`clock::StepGate`]; this only reads the
    /// bus and performs the step.
    fn step_clock_if_needed(&self, now: Stamp, gate: &mut StepGate) {
        let vcfg = &self.inner.cfg.vehicle;
        let max_age = vcfg.max_age_ms;
        let fresh = self.inner.bus.read(|s| {
            s.utc_unix_ms
                .filter(|u| {
                    matches!(u.source, DataSource::Iap2Location | DataSource::Gpsd)
                        && u.is_fresh(now, max_age)
                })
                .map(|u| (u.value, u.at))
        });
        let Some((gnss_ms, at)) = fresh else {
            gate.forget();
            return;
        };
        // One reading stays fresh over several ticks and would confirm itself.
        if !gate.is_new_reading(at.mono_ms) {
            return;
        }
        match gate.observe(
            now.unix_ms,
            gnss_ms,
            at.age_ms(now),
            vcfg.clock_step_threshold_s,
        ) {
            GateVerdict::Wait => {}
            GateVerdict::Ahead => warn!(
                local_ms = now.unix_ms,
                gnss_ms, "local clock is ahead of GNSS time; leaving it alone"
            ),
            GateVerdict::Step(target) => match clock::step_to(target) {
                Ok(()) => info!(target, "system clock stepped from GNSS time"),
                Err(e) => warn!("clock step from GNSS failed: {e}"),
            },
        }
    }
}

fn spawn_source<S>(
    tasks: &mut JoinSet<()>,
    source: S,
    sink: mpsc::Sender<VehicleReading>,
    shutdown: Shutdown,
) where
    S: VehicleDataSource + 'static,
{
    tasks.spawn(async move {
        let id = source.id();
        match source.run(sink, shutdown).await {
            Ok(()) => info!(source = id.as_str(), "vehicle source stopped"),
            Err(e) => warn!(source = id.as_str(), "vehicle source cannot run: {e}"),
        }
    });
}

/// Merges the samples of one status update into the kept status: a new sample
/// replaces the kept one of the same slot. At most [`MAX_SEEN`] `Extra` samples
/// are kept (the ones seen first win); the mapped samples (range, temperatures,
/// range warning) are always kept. Returns how many samples were discarded.
fn merge_status(last: &mut Vec<VehicleSample>, samples: Vec<VehicleSample>) -> usize {
    for sample in samples {
        match last.iter_mut().find(|old| same_slot(old, &sample)) {
            Some(slot) => *slot = sample,
            None => last.push(sample),
        }
    }
    let before = last.len();
    let mut extras = 0usize;
    last.retain(|sample| {
        if matches!(sample, VehicleSample::Extra { .. }) {
            extras += 1;
            extras <= MAX_SEEN
        } else {
            true
        }
    });
    before - last.len()
}

fn hex(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Rounds to `places` decimal places.
fn round_to(value: f64, places: i32) -> f64 {
    let factor = 10f64.powi(places);
    (value * factor).round() / factor
}

/// Compact, unit-converted JSON for the assistant and the HTTP status endpoint.
///
/// Each field is `{"value", "unit", "source", "age_ms"}`. A value older than
/// `vehicle.max_age_ms` is reported as `null` with its age; a field never reported
/// is `null`. Units follow `general.units`. Numbers are rounded: one decimal (two
/// for volts), position to 6 decimals of a degree and 1 decimal for metres.
///
/// Top-level `low_range` is true when the car's own warning is on or the fresh
/// range is within `vehicle.low_range_km`. `fuel_litres` is the fresh fuel level
/// times `vehicle.tank_litres`.
pub fn summary(state: &VehicleState, cfg: &Config, now: Stamp) -> Value {
    let max_age = cfg.vehicle.max_age_ms;
    let imperial = matches!(cfg.general.units, Units::Imperial);
    let motion = state.motion(now, max_age, cfg.safety.moving_threshold_mps);
    let mut out = Map::new();
    out.insert(
        "units".into(),
        json!(if imperial { "imperial" } else { "metric" }),
    );
    out.insert("motion".into(), motion_name(motion));
    out.insert(
        "position".into(),
        match &state.position {
            None => Value::Null,
            Some(p) => {
                let age = p.at.age_ms(now);
                let fresh = age <= max_age;
                let fix = p.value;
                json!({
                    "value": if fresh { json!({
                        "lat": round_to(fix.point.lat, 6),
                        "lon": round_to(fix.point.lon, 6),
                        "altitude_m": fix.altitude_m.map(|a| round_to(f64::from(a), 1)),
                        "accuracy_m": fix.accuracy_m.map(|a| round_to(f64::from(a), 1)),
                        "satellites": fix.satellites,
                        "quality": quality_name(fix.quality),
                    }) } else { Value::Null },
                    "source": p.source.as_str(),
                    "age_ms": age,
                })
            }
        },
    );
    let q = |slot: &Option<Sourced<f32>>, quantity: Quantity| {
        numeric(
            slot.as_ref().map(|s| (s.value.into(), s.source, s.at)),
            now,
            max_age,
            quantity,
            imperial,
        )
    };
    out.insert("speed".into(), q(&state.speed_mps, Quantity::Speed));
    out.insert("heading".into(), q(&state.heading_deg, Quantity::Degrees));
    out.insert(
        "fuel_level".into(),
        q(&state.fuel_level_pct, Quantity::Percent),
    );
    out.insert("range".into(), q(&state.range_km, Quantity::Distance));
    out.insert(
        "outside_temp".into(),
        q(&state.outside_temp_c, Quantity::Temperature),
    );
    out.insert(
        "inside_temp".into(),
        q(&state.inside_temp_c, Quantity::Temperature),
    );
    out.insert("engine_rpm".into(), q(&state.engine_rpm, Quantity::Rpm));
    out.insert(
        "coolant_temp".into(),
        q(&state.coolant_temp_c, Quantity::Temperature),
    );
    out.insert(
        "engine_load".into(),
        q(&state.engine_load_pct, Quantity::Percent),
    );
    out.insert("throttle".into(), q(&state.throttle_pct, Quantity::Percent));
    out.insert(
        "intake_temp".into(),
        q(&state.intake_temp_c, Quantity::Temperature),
    );
    out.insert(
        "fuel_rate".into(),
        q(&state.fuel_rate_lph, Quantity::FuelRate),
    );
    out.insert("battery".into(), q(&state.battery_volts, Quantity::Volts));
    out.insert(
        "barometric_pressure".into(),
        q(&state.barometric_kpa, Quantity::Kpa),
    );
    out.insert(
        "odometer".into(),
        numeric(
            state
                .odometer_km
                .as_ref()
                .map(|s| (s.value, s.source, s.at)),
            now,
            max_age,
            Quantity::Distance,
            imperial,
        ),
    );
    out.insert(
        "range_warning".into(),
        raw_field(state.range_warning.as_ref(), now, max_age),
    );
    out.insert(
        "parked".into(),
        raw_field(state.parked.as_ref(), now, max_age),
    );
    out.insert("gear".into(), raw_field(state.gear.as_ref(), now, max_age));
    out.insert(
        "night_mode".into(),
        raw_field(state.night_mode.as_ref(), now, max_age),
    );
    let fresh_range = state
        .range_km
        .filter(|r| r.is_fresh(now, max_age))
        .map(|r| r.value);
    let car_warning = state
        .range_warning
        .filter(|w| w.is_fresh(now, max_age))
        .is_some_and(|w| w.value);
    let low =
        car_warning || fresh_range.is_some_and(|r| needs_fuel_within(r, cfg.vehicle.low_range_km));
    out.insert("low_range".into(), json!(low));
    let fuel_litres = state
        .fuel_level_pct
        .filter(|f| f.is_fresh(now, max_age))
        .map(|f| {
            round_to(
                f64::from(f.value) / 100.0 * f64::from(cfg.vehicle.tank_litres),
                1,
            )
        });
    out.insert("fuel_litres".into(), json!(fuel_litres));
    let mut extra = Map::new();
    for (name, s) in &state.extra {
        extra.insert(
            name.clone(),
            json!({
                "value": if s.at.age_ms(now) <= max_age { json!(s.value) } else { Value::Null },
                "source": s.source.as_str(),
                "age_ms": s.at.age_ms(now),
            }),
        );
    }
    out.insert("extra".into(), Value::Object(extra));
    out.insert(
        "car".into(),
        match &state.car {
            None => Value::Null,
            Some(c) => json!({
                "name": c.name,
                "manufacturer": c.manufacturer,
                "model": c.model,
                "firmware": c.firmware,
            }),
        },
    );
    out.insert("fields_known".into(), json!(state.populated_fields()));
    Value::Object(out)
}

#[derive(Clone, Copy)]
enum Quantity {
    Speed,
    Distance,
    Temperature,
    FuelRate,
    Percent,
    Volts,
    Kpa,
    Rpm,
    Degrees,
}

impl Quantity {
    fn convert(self, metric: f64, imperial: bool) -> (f64, &'static str) {
        match (self, imperial) {
            (Self::Speed, true) => (metric * 2.236_936, "mph"),
            (Self::Speed, false) => (metric * 3.6, "km/h"),
            (Self::Distance, true) => (metric * 0.621_371, "mi"),
            (Self::Distance, false) => (metric, "km"),
            (Self::Temperature, true) => (metric * 9.0 / 5.0 + 32.0, "F"),
            (Self::Temperature, false) => (metric, "C"),
            (Self::FuelRate, true) => (metric * 0.264_172, "gal/h"),
            (Self::FuelRate, false) => (metric, "L/h"),
            (Self::Percent, _) => (metric, "%"),
            (Self::Volts, _) => (metric, "V"),
            (Self::Kpa, _) => (metric, "kPa"),
            (Self::Rpm, _) => (metric, "rpm"),
            (Self::Degrees, _) => (metric, "deg"),
        }
    }

    fn places(self) -> i32 {
        match self {
            Self::Volts => 2,
            _ => 1,
        }
    }
}

fn numeric(
    slot: Option<(f64, DataSource, Stamp)>,
    now: Stamp,
    max_age: u64,
    quantity: Quantity,
    imperial: bool,
) -> Value {
    let Some((value, source, at)) = slot else {
        return Value::Null;
    };
    let (converted, unit) = quantity.convert(value, imperial);
    let age = at.age_ms(now);
    json!({
        "value": if age <= max_age { json!(round_to(converted, quantity.places())) } else { Value::Null },
        "unit": unit,
        "source": source.as_str(),
        "age_ms": age,
    })
}

fn raw_field<T: Serialize + Copy>(slot: Option<&Sourced<T>>, now: Stamp, max_age: u64) -> Value {
    let Some(s) = slot else {
        return Value::Null;
    };
    let age = s.at.age_ms(now);
    json!({
        "value": if age <= max_age { serde_json::to_value(s.value).unwrap_or(Value::Null) } else { Value::Null },
        "source": s.source.as_str(),
        "age_ms": age,
    })
}

fn motion_name(m: MotionState) -> Value {
    serde_json::to_value(m).unwrap_or(Value::Null)
}

fn quality_name(q: FixQuality) -> Value {
    serde_json::to_value(q).unwrap_or(Value::Null)
}

#[cfg(test)]
mod tests {
    use super::*;
    use carlink_core::nav::GeoPoint;
    use carlink_core::vehicle::{DataSource as Src, Gear, GeoFix};

    fn hub_with(cfg: Config) -> (VehicleHub, VehicleBus, EventBus) {
        let bus = VehicleBus::new(cfg.vehicle.stale_after_ms);
        let events = EventBus::new(16);
        let hub = VehicleHub::new(Arc::new(cfg), bus.clone(), events.clone());
        (hub, bus, events)
    }

    fn test_config() -> Config {
        let mut cfg = Config::default();
        cfg.vehicle.nmea_fifo = None;
        cfg
    }

    fn checked(body: &str) -> String {
        let sum = body.bytes().fold(0u8, |a, b| a ^ b);
        format!("${body}*{sum:02X}")
    }

    #[test]
    fn nmea_from_the_car_updates_the_bus_and_counts() {
        let (hub, bus, _) = hub_with(test_config());
        let gga = checked("GPGGA,120000.00,4851.402000,N,00221.102000,E,6,17,0.8,35.0,M,44.8,M,,");
        hub.ingest_nmea(&gga, Src::Iap2Location);
        hub.ingest_nmea(
            &checked("PASCD,43200.000,C,D,1,1,0.00,10.556"),
            Src::Iap2Location,
        );
        hub.ingest_nmea(
            "$GPGGA,120000.00,4851.402000,N,00221.102000,E,6,17,0.8,35.0,M,44.8,M,,*00",
            Src::Iap2Location,
        );
        let snap = bus.snapshot();
        assert!(snap.position.is_some());
        assert_eq!(snap.gear.unwrap().value, Gear::Drive);
        assert_eq!(snap.speed_mps.unwrap().value, 10.556);
        assert_eq!(
            hub.stats(),
            HubStats {
                nmea_ok: 2,
                nmea_bad: 1,
                status_updates: 0
            }
        );
    }

    /// One report as SYNC 4 sends it: six of ten wheel speed slots are filled.
    fn car_report(time: &str, day_s: f64, speed: f32) -> [String; 3] {
        let slots: String = (0..10)
            .map(|i| format!(",0.{i}0,{:.3}", if i < 6 { speed } else { 0.0 }))
            .collect();
        [
            checked(&format!(
                "GPGGA,{time},4851.402000,N,00221.102000,E,1,30,0.5,35.0,M,,M,,"
            )),
            checked(&format!(
                "GPRMC,{time},A,4851.402000,N,00221.102000,E,58.3,071.6,210926,,,A"
            )),
            checked(&format!("PASCD,{day_s:.3},C,D,0,10{slots}")),
        ]
    }

    #[test]
    fn a_driving_car_is_moving_at_its_speed() {
        let cfg = test_config();
        let threshold = cfg.safety.moving_threshold_mps;
        let (hub, bus, _) = hub_with(cfg);
        for sentence in car_report("120000.35", 43_200.359, 30.0) {
            hub.ingest_nmea(&sentence, Src::Iap2Location);
        }
        let snap = bus.snapshot();
        assert!(snap.speed_mps.unwrap().value > 25.0, "{:?}", snap.speed_mps);
        assert_eq!(
            snap.motion(Stamp::now(), 3_000, threshold),
            MotionState::Moving
        );
    }

    #[test]
    fn a_whole_car_report_is_published_once() {
        let (hub, bus, _) = hub_with(test_config());
        let mut epochs = bus.epochs();
        let [gga, rmc, pascd] = car_report("120000.35", 43_200.359, 30.0);
        hub.ingest_nmea(&gga, Src::Iap2Location);
        hub.ingest_nmea(&rmc, Src::Iap2Location);
        assert_eq!(epochs.try_next(), None);
        hub.ingest_nmea(&pascd, Src::Iap2Location);
        let epoch = epochs.try_next().expect("complete with PASCD");
        assert_eq!(epoch.source, Src::Iap2Location);
        assert_eq!(epoch.position.unwrap().satellites, Some(30));
        // the bus takes only the wheel speed; the report has both
        assert!((epoch.gps_speed_mps.unwrap() - 29.99).abs() < 0.01);
        assert_eq!(epoch.course_deg, Some(71.6));
        assert_eq!(Some(epoch.gps_ms), nmea::utc_ms("120000.35", "210926"));
        assert_eq!(epoch.wheel.len(), 6);
        assert_eq!(epoch.wheel[5].gps_ms, epoch.gps_ms + 509);
        assert_eq!(epochs.try_next(), None);
    }

    #[tokio::test]
    async fn a_report_without_its_end_is_published_after_a_moment() {
        let (hub, bus, _) = hub_with(test_config());
        let mut epochs = bus.epochs();
        let (trigger, shutdown) = carlink_core::ShutdownHandle::new();
        let run = tokio::spawn(hub.clone().run(shutdown));
        let [gga, ..] = car_report("120000.35", 43_200.359, 30.0);
        hub.ingest_nmea(&gga, Src::Iap2Location);
        assert_eq!(epochs.try_next(), None);
        let epoch = tokio::time::timeout(Duration::from_secs(5), epochs.next())
            .await
            .expect("published without the next report")
            .unwrap();
        assert!(epoch.position.is_some() && epoch.wheel.is_empty());
        trigger.trigger();
        run.await.unwrap().unwrap();
    }

    #[test]
    fn a_lost_link_drops_the_open_report() {
        let (hub, bus, _) = hub_with(test_config());
        let mut epochs = bus.epochs();
        let [gga, _, pascd] = car_report("120000.35", 43_200.359, 30.0);
        hub.ingest_nmea(&gga, Src::Iap2Location);
        hub.source_lost(Src::Iap2VehicleStatus);
        hub.ingest_nmea(&pascd, Src::Iap2Location);
        assert_eq!(epochs.try_next(), None);
    }

    #[test]
    fn several_sentences_in_one_feed_are_each_counted() {
        let (hub, bus, _) = hub_with(test_config());
        let feed = format!(
            "{}\r\n{}\n",
            checked("PASCD,1,C,D,1,1,0.00,12.0"),
            checked("GPHDT,10.0,T")
        );
        hub.ingest_nmea(&feed, Src::Iap2Location);
        assert_eq!(hub.stats().nmea_ok, 2);
        assert_eq!(bus.snapshot().heading_deg.unwrap().value, 10.0);
    }

    #[test]
    fn oversized_sentences_are_rejected() {
        let (hub, bus, _) = hub_with(test_config());
        let long = checked(&format!("GPHDT,{}", "1".repeat(300)));
        hub.ingest_nmea(&long, Src::Iap2Location);
        assert_eq!(hub.stats().nmea_bad, 1);
        assert_eq!(hub.stats().nmea_ok, 0);
        assert!(bus.snapshot().heading_deg.is_none());
    }

    #[test]
    fn rmc_only_feed_gives_position_heading_and_speed() {
        let (hub, bus, _) = hub_with(test_config());
        hub.ingest_nmea(
            &checked("GPRMC,120000.00,A,4851.402000,N,00221.102000,E,21.208,218.18,210926,,,E"),
            Src::Iap2Location,
        );
        let snap = bus.snapshot();
        let pos = snap.position.expect("position from RMC");
        assert_eq!(pos.value.quality, FixQuality::Gps);
        assert_eq!(snap.heading_deg.unwrap().value, 218.18);
        assert!(snap.speed_mps.is_some());
        assert!(snap.utc_unix_ms.is_some());
    }

    #[test]
    fn gga_and_rmc_keep_the_gga_quality() {
        let (hub, bus, _) = hub_with(test_config());
        hub.ingest_nmea(
            &checked("GPGGA,120000.00,4851.402000,N,00221.102000,E,6,17,0.8,35.0,M,44.8,M,,"),
            Src::Iap2Location,
        );
        hub.ingest_nmea(
            &checked("GPRMC,120000.00,A,4851.402000,N,00221.102000,E,21.208,218.18,210926,,,E"),
            Src::Iap2Location,
        );
        assert_eq!(
            bus.snapshot().position.unwrap().value.quality,
            FixQuality::DeadReckoning
        );
    }

    #[test]
    fn hdt_suppresses_the_rmc_course() {
        let (hub, bus, _) = hub_with(test_config());
        hub.ingest_nmea(&checked("GPHDT,90.0,T"), Src::Iap2Location);
        hub.ingest_nmea(
            &checked("GPRMC,120000.00,A,4851.402000,N,00221.102000,E,21.208,218.18,210926,,,E"),
            Src::Iap2Location,
        );
        assert_eq!(bus.snapshot().heading_deg.unwrap().value, 90.0);
    }

    #[test]
    fn car_nmea_beats_gpsd_while_fresh() {
        let (hub, bus, _) = hub_with(test_config());
        hub.ingest(VehicleReading::now(Src::Gpsd, VehicleSample::SpeedMps(3.0)));
        hub.ingest_nmea(&checked("PASCD,1,C,D,1,1,0.00,12.0"), Src::Iap2Location);
        hub.ingest(VehicleReading::now(Src::Gpsd, VehicleSample::SpeedMps(4.0)));
        assert_eq!(bus.snapshot().speed_mps.unwrap().source, Src::Iap2Location);
    }

    #[test]
    fn iap2_status_is_converted_and_counted() {
        let (hub, bus, _) = hub_with(test_config());
        hub.ingest_iap2_status(&Iap2VehicleStatus {
            range: Some(300),
            outside_temperature: Some(12),
            other: vec![(77, vec![1, 2])],
            ..Iap2VehicleStatus::default()
        });
        let snap = bus.snapshot();
        assert_eq!(snap.range_km.unwrap().value, 300.0);
        assert_eq!(snap.outside_temp_c.unwrap().source, Src::Iap2VehicleStatus);
        assert_eq!(hub.stats().status_updates, 1);
    }

    #[test]
    fn car_status_stays_fresh_between_updates_and_clears_on_link_loss() {
        let mut cfg = test_config();
        cfg.vehicle.estimate_range = false;
        cfg.general.units = Units::Metric;
        let (hub, bus, _) = hub_with(cfg.clone());
        hub.ingest_iap2_status(&Iap2VehicleStatus {
            range: Some(300),
            outside_temperature: Some(12),
            ..Iap2VehicleStatus::default()
        });
        // 60 s later with no new status update: the car values are still there
        let later = Stamp::new(mono_ms() + 60_000, carlink_core::time::unix_ms() + 60_000);
        hub.derive(later);
        let v = bus.read(|s| summary(s, &cfg, later));
        assert_eq!(v["range"]["value"], 300.0);
        assert_eq!(v["range"]["source"], "iap2_vehicle_status");
        assert_eq!(v["outside_temp"]["value"], 12.0);
        assert_eq!(
            bus.snapshot().range_km.unwrap().source,
            Src::Iap2VehicleStatus
        );

        // link lost: the range is gone and the next derive does not bring it back
        hub.source_lost(Src::Iap2VehicleStatus);
        assert!(bus.snapshot().range_km.is_none());
        hub.derive(Stamp::now());
        assert!(bus.snapshot().range_km.is_none());
    }

    #[test]
    fn unmapped_status_parameters_become_extras_on_the_bus() {
        let (hub, bus, _) = hub_with(test_config());
        hub.ingest_iap2_status(&Iap2VehicleStatus {
            other: vec![(10, vec![0x00, 0x2A])],
            ..Iap2VehicleStatus::default()
        });
        let snap = bus.snapshot();
        let extra = snap.extra.get("iap2_range_diesel_raw").expect("extra");
        assert_eq!(extra.value, 42.0);
    }

    #[test]
    fn car_range_warning_raises_its_toast_once_per_edge() {
        let (hub, _bus, events) = hub_with(test_config());
        let mut rx = events.subscribe();
        hub.ingest_iap2_status(&Iap2VehicleStatus {
            range_warning: Some(true),
            ..Iap2VehicleStatus::default()
        });
        hub.derive(Stamp::now());
        match rx.try_recv() {
            Ok(carlink_core::CoreEvent::Toast { text, .. }) => {
                assert!(text.contains("Low fuel warning from the car"), "{text}");
            }
            other => panic!("expected toast, got {other:?}"),
        }
        hub.derive(Stamp::now());
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn source_lost_clears_only_that_source() {
        let (hub, bus, _) = hub_with(test_config());
        hub.ingest(VehicleReading::now(
            Src::Obd2,
            VehicleSample::EngineRpm(800.0),
        ));
        hub.ingest(VehicleReading::now(Src::Gpsd, VehicleSample::SpeedMps(1.0)));
        hub.source_lost(Src::Obd2);
        let snap = bus.snapshot();
        assert!(snap.engine_rpm.is_none());
        assert!(snap.speed_mps.is_some());
    }

    #[test]
    fn losing_either_iap2_source_clears_both() {
        for lost in [Src::Iap2Location, Src::Iap2VehicleStatus] {
            let (hub, bus, _) = hub_with(test_config());
            hub.ingest_iap2_status(&Iap2VehicleStatus {
                range: Some(300),
                outside_temperature: Some(12),
                range_warning: Some(false),
                ..Iap2VehicleStatus::default()
            });
            hub.ingest_nmea(&checked("GPHDT,90.0,T"), Src::Iap2Location);
            hub.ingest_nmea(&checked("PASCD,1,C,D,1,1,0.00,12.0"), Src::Iap2Location);
            hub.ingest(VehicleReading::now(
                Src::Obd2,
                VehicleSample::EngineRpm(800.0),
            ));
            hub.source_lost(lost);
            let snap = bus.snapshot();
            assert!(snap.range_km.is_none(), "{lost:?}");
            assert!(snap.outside_temp_c.is_none());
            assert!(snap.range_warning.is_none());
            assert!(snap.heading_deg.is_none());
            assert!(snap.gear.is_none());
            assert!(snap.engine_rpm.is_some(), "another source is kept");
            // after a reconnect an RMC-only feed is used at once
            hub.ingest_nmea(
                &checked("GPRMC,120000.00,A,4851.402000,N,00221.102000,E,21.208,218.18,210926,,,E"),
                Src::Iap2Location,
            );
            let snap = bus.snapshot();
            assert_eq!(snap.heading_deg.unwrap().value, 218.18);
            assert!(snap.speed_mps.is_some());
        }
    }

    #[test]
    fn mapped_status_changes_are_counted_and_saturate() {
        let (hub, _bus, _) = hub_with(test_config());
        let send = |range: Option<u16>, outside: Option<i16>| {
            hub.ingest_iap2_status(&Iap2VehicleStatus {
                range,
                outside_temperature: outside,
                ..Iap2VehicleStatus::default()
            });
            lock(&hub.inner.seen_mapped).expect("seen").changes
        };
        assert_eq!(send(Some(300), Some(12)), 0);
        assert_eq!(send(Some(300), Some(12)), 0);
        // an update with only some of the parameters is not a change
        assert_eq!(send(None, Some(12)), 0);
        assert_eq!(send(Some(300), None), 0);
        assert_eq!(send(Some(299), None), 1);
        assert_eq!(send(None, Some(13)), 2);
        for i in 0..20u16 {
            send(Some(200 - i), None);
        }
        let seen = lock(&hub.inner.seen_mapped).expect("seen");
        assert_eq!(seen.changes, STATUS_CHANGE_INFO_LOGS);
        assert_eq!(seen.raw.range, Some(181));
        assert_eq!(seen.raw.outside_temperature, Some(13));
    }

    #[test]
    fn a_status_parameter_seen_late_is_still_logged_at_info() {
        let (hub, _bus, _) = hub_with(test_config());
        let range = |km| Iap2VehicleStatus {
            range: Some(km),
            ..Iap2VehicleStatus::default()
        };
        assert!(hub.log_mapped_status(&range(300), 1));
        for i in 0..STATUS_CHANGE_INFO_LOGS {
            assert!(hub.log_mapped_status(&range(200 - u16::from(i)), 1));
        }
        assert!(!hub.log_mapped_status(&range(100), 1), "budget used up");
        let inside = Iap2VehicleStatus {
            inside_temperature: Some(21),
            ..Iap2VehicleStatus::default()
        };
        assert!(hub.log_mapped_status(&inside, 1), "first contact");
        assert!(!hub.log_mapped_status(&range(99), 1));
    }

    /// Not on Linux, where a confirmed offset would really step the clock.
    #[cfg(not(target_os = "linux"))]
    #[test]
    fn one_gnss_reading_does_not_confirm_itself() {
        let (hub, _bus, _) = hub_with(test_config());
        let mut gate = StepGate::default();
        let start = Stamp::now();
        let ahead = start.unix_ms + 3_600_000;
        let later = |ms| Stamp::new(start.mono_ms + ms, start.unix_ms + ms);
        let ingest = |ms| {
            hub.ingest(VehicleReading {
                source: Src::Gpsd,
                at: later(ms),
                sample: VehicleSample::UtcUnixMs(ahead + ms),
            });
        };
        ingest(0);
        for tick in 0..5 {
            hub.step_clock_if_needed(later(tick * 1_000), &mut gate);
        }
        assert!(!gate.is_done());
        ingest(5_000);
        hub.step_clock_if_needed(later(5_000), &mut gate);
        assert!(gate.is_done());
    }

    #[test]
    fn dropped_status_values_warn_once_per_field_and_reason() {
        let (hub, _bus, _) = hub_with(test_config());
        let dropped = |field, raw, reason| Dropped { field, raw, reason };
        let hot = [dropped(
            StatusField::OutsideTemperature,
            95,
            DropReason::Implausible,
        )];
        assert_eq!(hub.log_dropped_status(&hot), 1);
        assert_eq!(hub.log_dropped_status(&hot), 0);
        let more = [
            dropped(
                StatusField::OutsideTemperature,
                0x7FFF,
                DropReason::Sentinel,
            ),
            dropped(StatusField::InsideTemperature, 95, DropReason::Implausible),
            dropped(StatusField::Range, 0xFFFF, DropReason::Sentinel),
        ];
        assert_eq!(hub.log_dropped_status(&more), 3);
        assert_eq!(hub.log_dropped_status(&more), 0);
    }

    #[test]
    fn a_value_the_car_withdraws_is_not_refreshed_any_more() {
        let mut cfg = test_config();
        cfg.vehicle.estimate_range = false;
        let max_age = cfg.vehicle.max_age_ms;
        let (hub, bus, _) = hub_with(cfg);
        hub.ingest_iap2_status(&Iap2VehicleStatus {
            range: Some(300),
            outside_temperature: Some(12),
            ..Iap2VehicleStatus::default()
        });
        hub.ingest_iap2_status(&Iap2VehicleStatus {
            range: Some(0xFFFF),
            ..Iap2VehicleStatus::default()
        });
        let later = Stamp::new(mono_ms() + 60_000, carlink_core::time::unix_ms() + 60_000);
        hub.derive(later);
        let snap = bus.snapshot();
        assert!(!snap.range_km.unwrap().is_fresh(later, max_age));
        assert!(snap.outside_temp_c.unwrap().is_fresh(later, max_age));
    }

    #[test]
    fn fahrenheit_car_temperatures_reach_the_bus_in_celsius() {
        let mut cfg = test_config();
        cfg.vehicle.iap2_temperature_unit = carlink_core::config::TemperatureUnit::Fahrenheit;
        let (hub, bus, _) = hub_with(cfg);
        hub.ingest_iap2_status(&Iap2VehicleStatus {
            outside_temperature: Some(95),
            ..Iap2VehicleStatus::default()
        });
        assert_eq!(bus.snapshot().outside_temp_c.unwrap().value, 35.0);
    }

    #[test]
    fn gpsd_gets_the_clean_sentence() {
        let (mut hub, _bus, _) = hub_with(test_config());
        let (tx, mut rx) = mpsc::channel(4);
        Arc::get_mut(&mut hub.inner).expect("sole owner").fifo_tx = Some(tx);
        let clean = checked("GPHDT,90.0,T");
        hub.ingest_nmea(&format!("\u{0}xx{clean}\u{0}\r\n"), Src::Iap2Location);
        assert_eq!(rx.try_recv().unwrap(), clean);
        // only the car's own sentences are forwarded
        hub.ingest_nmea(&clean, Src::Mock);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn derived_range_is_published_only_without_a_car_range() {
        let mut cfg = test_config();
        cfg.vehicle.low_range_km = 400.0;
        let (hub, bus, events) = hub_with(cfg);
        let mut rx = events.subscribe();
        hub.ingest(VehicleReading::now(
            Src::Obd2,
            VehicleSample::FuelLevelPct(50.0),
        ));
        hub.derive(Stamp::now());
        let range = bus.snapshot().range_km.expect("derived range");
        assert_eq!(range.source, Src::Derived);
        assert!((range.value - 317.3).abs() < 0.2);
        // low-range toast on the edge (threshold 400 km, range 317 km)
        match rx.try_recv() {
            Ok(carlink_core::CoreEvent::Toast { level, text }) => {
                assert_eq!(level, ToastLevel::Warning);
                assert!(text.contains("fuel stop"), "{text}");
            }
            other => panic!("expected toast, got {other:?}"),
        }
        // a car range replaces the derived one
        hub.ingest(VehicleReading::now(
            Src::Iap2VehicleStatus,
            VehicleSample::RangeKm(250.0),
        ));
        hub.derive(Stamp::now());
        assert_eq!(
            bus.snapshot().range_km.unwrap().source,
            Src::Iap2VehicleStatus
        );
    }

    #[test]
    fn estimate_range_off_publishes_nothing() {
        let mut cfg = test_config();
        cfg.vehicle.estimate_range = false;
        let (hub, bus, _) = hub_with(cfg);
        hub.ingest(VehicleReading::now(
            Src::Obd2,
            VehicleSample::FuelLevelPct(50.0),
        ));
        hub.derive(Stamp::now());
        assert!(bus.snapshot().range_km.is_none());
    }

    #[test]
    fn summary_reports_units_stale_values_and_motion() {
        let cfg = test_config();
        let mut state = VehicleState::default();
        let now = Stamp::new(100_000, 0);
        state.apply(
            &VehicleReading {
                source: Src::Iap2Location,
                at: Stamp::new(99_900, 0),
                sample: VehicleSample::SpeedMps(10.0),
            },
            5000,
        );
        state.apply(
            &VehicleReading {
                source: Src::Obd2,
                at: Stamp::new(1, 0),
                sample: VehicleSample::FuelLevelPct(40.0),
            },
            5000,
        );
        state.apply(
            &VehicleReading {
                source: Src::Iap2Location,
                at: Stamp::new(99_900, 0),
                sample: VehicleSample::Position(GeoFix::new(
                    GeoPoint::new(30.0, -97.0),
                    FixQuality::Gps,
                )),
            },
            5000,
        );
        let v = summary(&state, &cfg, now);
        // default units are imperial: 10 m/s is about 22.4 mph (one decimal)
        let speed = &v["speed"];
        assert_eq!(speed["unit"], "mph");
        assert_eq!(speed["value"].as_f64(), Some(22.4));
        assert_eq!(speed["age_ms"], 100);
        // fuel level is older than max_age_ms: value null, age kept
        assert!(v["fuel_level"]["value"].is_null());
        assert_eq!(v["fuel_level"]["source"], "obd2");
        assert_eq!(v["motion"], "moving");
        assert_eq!(v["position"]["value"]["quality"], "gps");
        assert!(v["range"].is_null());
        assert_eq!(v["fields_known"], 3);
    }

    #[test]
    fn summary_rounds_position_and_reports_fuel_and_low_range() {
        let mut cfg = test_config();
        cfg.general.units = Units::Metric;
        cfg.vehicle.low_range_km = 80.0;
        cfg.vehicle.tank_litres = 80.0;
        let now = Stamp::new(1_000, 0);
        let mut state = VehicleState::default();
        state.apply(
            &VehicleReading {
                source: Src::Iap2Location,
                at: now,
                sample: VehicleSample::Position(GeoFix {
                    altitude_m: Some(149.456_78),
                    ..GeoFix::new(
                        GeoPoint::new(30.267_212_345, -97.743_112_345),
                        FixQuality::Gps,
                    )
                }),
            },
            5000,
        );
        state.apply(
            &VehicleReading {
                source: Src::Obd2,
                at: now,
                sample: VehicleSample::FuelLevelPct(25.0),
            },
            5000,
        );
        state.apply(
            &VehicleReading {
                source: Src::Iap2VehicleStatus,
                at: now,
                sample: VehicleSample::RangeKm(60.0),
            },
            5000,
        );
        let v = summary(&state, &cfg, now);
        assert_eq!(v["position"]["value"]["lat"], 30.267212);
        assert_eq!(v["position"]["value"]["altitude_m"], 149.5);
        assert_eq!(v["fuel_litres"], 20.0);
        assert_eq!(v["low_range"], true);

        // not low, no fuel level: null fuel, false low_range
        let mut calm = VehicleState::default();
        calm.apply(
            &VehicleReading {
                source: Src::Iap2VehicleStatus,
                at: now,
                sample: VehicleSample::RangeKm(300.0),
            },
            5000,
        );
        let v = summary(&calm, &cfg, now);
        assert_eq!(v["low_range"], false);
        assert!(v["fuel_litres"].is_null());
    }

    #[test]
    fn summary_metric_and_stale_position() {
        let mut cfg = test_config();
        cfg.general.units = Units::Metric;
        let mut state = VehicleState::default();
        state.apply(
            &VehicleReading {
                source: Src::Iap2VehicleStatus,
                at: Stamp::new(0, 0),
                sample: VehicleSample::OutsideTempC(10.0),
            },
            5000,
        );
        state.apply(
            &VehicleReading {
                source: Src::Iap2Location,
                at: Stamp::new(0, 0),
                sample: VehicleSample::Position(GeoFix::new(
                    GeoPoint::new(30.0, -97.0),
                    FixQuality::Gps,
                )),
            },
            5000,
        );
        let v = summary(&state, &cfg, Stamp::new(50_000, 0));
        assert_eq!(v["units"], "metric");
        assert_eq!(v["outside_temp"]["unit"], "C");
        assert!(v["outside_temp"]["value"].is_null());
        assert!(v["position"]["value"].is_null());
        assert_eq!(v["motion"], "unknown");
    }

    #[test]
    fn summary_fahrenheit_conversion() {
        let mut cfg = test_config();
        cfg.general.units = Units::Imperial;
        let mut state = VehicleState::default();
        state.apply(
            &VehicleReading {
                source: Src::Iap2VehicleStatus,
                at: Stamp::new(0, 0),
                sample: VehicleSample::OutsideTempC(0.0),
            },
            5000,
        );
        let v = summary(&state, &cfg, Stamp::new(0, 0));
        assert_eq!(v["outside_temp"]["unit"], "F");
        assert_eq!(v["outside_temp"]["value"].as_f64(), Some(32.0));
        assert!(v["car"].is_null());
        assert!(v["extra"].as_object().unwrap().is_empty());
    }

    #[test]
    fn summary_of_an_empty_state_is_all_null() {
        let v = summary(&VehicleState::default(), &test_config(), Stamp::new(0, 0));
        assert!(v["speed"].is_null());
        assert!(v["position"].is_null());
        assert_eq!(v["motion"], "unknown");
        assert_eq!(v["low_range"], false);
    }

    const T0: Stamp = Stamp::new(1_000_000, 1_800_000_000_000);

    fn after(base: Stamp, ms: u64) -> Stamp {
        Stamp::new(base.mono_ms + ms, base.unix_ms + ms)
    }

    fn fuel_at(hub: &VehicleHub, pct: f32, at: Stamp) {
        hub.ingest(VehicleReading {
            source: Src::Obd2,
            at,
            sample: VehicleSample::FuelLevelPct(pct),
        });
    }

    #[test]
    fn derived_range_is_restamped_on_every_derive() {
        let (hub, bus, _) = hub_with(test_config());
        fuel_at(&hub, 50.0, T0);
        hub.derive(T0);
        let first = bus.snapshot().range_km.expect("derived range");
        assert_eq!(first.source, Src::Derived);
        assert_eq!(first.at, T0);
        let t1 = after(T0, 1_000);
        hub.derive(t1);
        let second = bus.snapshot().range_km.expect("derived range");
        assert_eq!(second.source, Src::Derived);
        assert_eq!(second.at, t1);
    }

    #[test]
    fn derived_range_follows_the_fuel_level_on_the_next_derive() {
        let (hub, bus, _) = hub_with(test_config());
        fuel_at(&hub, 50.0, T0);
        hub.derive(T0);
        let first = bus.snapshot().range_km.expect("derived range").value;
        let t1 = after(T0, 1_000);
        fuel_at(&hub, 40.0, t1);
        hub.derive(t1);
        let second = bus.snapshot().range_km.expect("derived range");
        assert_eq!(second.source, Src::Derived);
        assert!(
            second.value < first - 1.0,
            "range did not follow the fuel level: {first} -> {}",
            second.value
        );
    }

    #[test]
    fn derived_range_never_goes_stale_in_the_summary() {
        let cfg = test_config();
        let (hub, bus, _) = hub_with(cfg.clone());
        for i in 0..12u64 {
            let now = after(T0, i * 1_000);
            fuel_at(&hub, 50.0, now);
            hub.derive(now);
            // read just before the next tick, when the value is at its oldest
            let read_at = after(now, 999);
            let v = bus.read(|s| summary(s, &cfg, read_at));
            assert!(
                !v["range"]["value"].is_null(),
                "range went null at tick {i}: {}",
                v["range"]
            );
            assert_eq!(v["range"]["source"], "derived");
            assert!(v["range"]["age_ms"].as_u64().unwrap() < 1_000);
        }
    }

    #[test]
    fn a_fresh_car_range_still_wins_over_the_estimate() {
        let (hub, bus, _) = hub_with(test_config());
        fuel_at(&hub, 50.0, T0);
        hub.derive(T0);
        assert_eq!(bus.snapshot().range_km.unwrap().source, Src::Derived);
        let t1 = after(T0, 1_000);
        hub.ingest(VehicleReading {
            source: Src::Iap2VehicleStatus,
            at: t1,
            sample: VehicleSample::RangeKm(250.0),
        });
        for i in 0..3u64 {
            let now = after(t1, i * 1_000);
            fuel_at(&hub, 50.0, now);
            hub.derive(now);
            let range = bus.snapshot().range_km.unwrap();
            assert_eq!(range.source, Src::Iap2VehicleStatus);
            assert_eq!(range.value, 250.0);
            assert_eq!(range.at, t1);
        }
    }

    #[test]
    fn low_range_toast_uses_the_new_estimate() {
        let mut cfg = test_config();
        cfg.general.units = Units::Metric;
        cfg.vehicle.low_range_km = 200.0;
        let (hub, _bus, events) = hub_with(cfg);
        let mut rx = events.subscribe();
        fuel_at(&hub, 50.0, T0);
        hub.derive(T0);
        assert!(rx.try_recv().is_err(), "317 km is not low");
        // the level drops: the very next derive must see the new, low estimate
        let t1 = after(T0, 1_000);
        fuel_at(&hub, 10.0, t1);
        hub.derive(t1);
        match rx.try_recv() {
            Ok(carlink_core::CoreEvent::Toast { text, .. }) => {
                assert!(text.contains("fuel stop"), "{text}");
            }
            other => panic!("expected toast, got {other:?}"),
        }
    }

    #[test]
    fn pascd_speed_suppresses_the_rmc_speed() {
        let rmc =
            checked("GPRMC,120000.00,A,4851.402000,N,00221.102000,E,21.208,218.18,210926,,,E");
        let (hub, bus, _) = hub_with(test_config());
        hub.ingest_nmea(
            &checked("PASCD,43200.000,C,D,1,1,0.00,10.556"),
            Src::Iap2Location,
        );
        hub.ingest_nmea(&rmc, Src::Iap2Location);
        assert_eq!(bus.snapshot().speed_mps.unwrap().value, 10.556);
        // the rest of the RMC is still used
        assert!(bus.snapshot().position.is_some());

        // an RMC-only feed still sets the speed (21.208 knots is 10.91 m/s)
        let (hub, bus, _) = hub_with(test_config());
        hub.ingest_nmea(&rmc, Src::Iap2Location);
        let speed = bus.snapshot().speed_mps.expect("speed from RMC").value;
        assert!((speed - 10.910).abs() < 0.01, "{speed}");
    }

    fn extras(samples: &[VehicleSample]) -> usize {
        samples
            .iter()
            .filter(|s| matches!(s, VehicleSample::Extra { .. }))
            .count()
    }

    #[test]
    fn status_with_many_ids_stays_bounded() {
        let (hub, bus, _) = hub_with(test_config());
        // one update with 200 ids, then 200 updates with one id each
        let all: Vec<(u16, Vec<u8>)> = (0..200u16).map(|id| (id * 300, vec![1])).collect();
        hub.ingest_iap2_status(&Iap2VehicleStatus {
            range: Some(300),
            other: all,
            ..Iap2VehicleStatus::default()
        });
        for id in 0..200u16 {
            hub.ingest_iap2_status(&Iap2VehicleStatus {
                other: vec![(id, vec![id as u8, 0, 0, 7])],
                ..Iap2VehicleStatus::default()
            });
        }
        let kept = lock(&hub.inner.last_status).clone();
        assert!(extras(&kept) <= MAX_SEEN, "{} extras kept", extras(&kept));
        assert!(kept.contains(&VehicleSample::RangeKm(300.0)));
        assert!(bus.snapshot().extra.len() <= MAX_SEEN);
        assert!(lock(&hub.inner.seen_status).len() <= MAX_SEEN);
        hub.derive(Stamp::now());
        assert!(bus.snapshot().extra.len() <= MAX_SEEN);
    }

    #[test]
    fn merge_status_caps_extras_and_keeps_the_mapped_samples() {
        let mut last = Vec::new();
        let many: Vec<VehicleSample> = (0..200)
            .map(|i| VehicleSample::Extra {
                name: format!("x{i}"),
                value: f64::from(i),
            })
            .collect();
        assert_eq!(merge_status(&mut last, many), 200 - MAX_SEEN);
        assert_eq!(extras(&last), MAX_SEEN);
        // mapped samples arrive after the cap is reached and are still kept
        let mapped = vec![
            VehicleSample::RangeKm(100.0),
            VehicleSample::OutsideTempC(5.0),
            VehicleSample::InsideTempC(20.0),
            VehicleSample::RangeWarning(true),
            VehicleSample::Extra {
                name: "late".into(),
                value: 1.0,
            },
            // a kept extra is updated in place, not discarded
            VehicleSample::Extra {
                name: "x0".into(),
                value: 99.0,
            },
        ];
        assert_eq!(merge_status(&mut last, mapped), 1);
        assert_eq!(last.len(), MAX_SEEN + 4);
        assert!(last.contains(&VehicleSample::RangeWarning(true)));
        assert!(last.contains(&VehicleSample::Extra {
            name: "x0".into(),
            value: 99.0,
        }));
        // a newer mapped value replaces the kept one
        assert_eq!(
            merge_status(&mut last, vec![VehicleSample::RangeKm(90.0)]),
            0
        );
        assert!(last.contains(&VehicleSample::RangeKm(90.0)));
        assert!(!last.contains(&VehicleSample::RangeKm(100.0)));
    }

    #[test]
    fn large_and_changing_status_parameters_are_remembered_in_brief() {
        let (hub, _bus, _) = hub_with(test_config());
        for round in 0..20u8 {
            let mut big = vec![round; 40_000];
            big[39_999] = 0xEE;
            hub.ingest_iap2_status(&Iap2VehicleStatus {
                other: vec![(500, big)],
                ..Iap2VehicleStatus::default()
            });
        }
        let seen = lock(&hub.inner.seen_status);
        let entry = seen.get(&500).expect("tracked");
        assert_eq!(entry.head.len(), STATUS_LOG_BYTES);
        assert_eq!(entry.head[0], 19);
        assert_eq!(entry.len, 40_000);
        // 19 changes happened; only the first few count as info logs
        assert_eq!(entry.changes, STATUS_CHANGE_INFO_LOGS);
    }

    #[tokio::test]
    async fn run_stops_on_shutdown_with_no_sources() {
        let (hub, _, _) = hub_with(test_config());
        let (handle, shutdown) = carlink_core::ShutdownHandle::new();
        let task = tokio::spawn(hub.run(shutdown));
        handle.trigger();
        let result = tokio::time::timeout(Duration::from_secs(5), task).await;
        assert!(matches!(result, Ok(Ok(Ok(())))));
    }
}
