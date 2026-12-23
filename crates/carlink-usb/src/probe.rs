//! The `carlink-probe` run: presents the iPhone identity, logs the car's ep0
//! requests, ACKs the role switch, samples the Pi's power while VBUS may dip,
//! and optionally flips to host to list the car's interfaces (spec 01 section
//! 5.2 and spec 05 section 2, requirement R1).
//!
//! Every line is appended to `usb.power.probe_log_path` with an fsync, the ep0
//! requests included, so the evidence survives a brown-out. At start the
//! previous run's log tail is read: an ACK without a matching `window-complete`
//! means the last run died inside the power window, which is the VBUS-dip
//! verdict. SIGINT and SIGTERM stop the run cleanly.

#![allow(unsafe_code)]

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use carlink_core::config::Config;
use carlink_core::fsutil;

use crate::UsbError;
use crate::car;
use crate::descriptors;
use crate::driver;
use crate::ffs::{self, Ep0Outcome, Ep0Settings, LineSink};
use crate::gadget;
use crate::host::{self, Scanner};
use crate::identity;
pub use crate::probe_types::{ProbeMode, ProbeReport};
use crate::role;
use crate::sysfs::{read_optional, write_attr};

/// Below this external 5 V reading the probe calls it a dip (spec 01 section 9).
pub const DIP_THRESHOLD_V: f64 = 4.7;
/// Bytes of the previous log read for the verdict.
const VERDICT_TAIL_BYTES: u64 = 64 * 1024;

/// Set by the signal handlers.
static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(_signal: libc::c_int) {
    STOP.store(true, Ordering::Relaxed);
}

/// Installs SIGINT and SIGTERM handlers that stop the probe, and returns the
/// flag they set.
pub fn install_signal_handlers() -> &'static AtomicBool {
    let handler = on_signal as extern "C" fn(libc::c_int);
    // SAFETY: the handler only stores into a static atomic, which is safe to do
    // from a signal context; the handler stays installed for the process.
    unsafe {
        libc::signal(libc::SIGINT, handler as libc::sighandler_t);
        libc::signal(libc::SIGTERM, handler as libc::sighandler_t);
    }
    &STOP
}

/// Parses `vcgencmd pmic_read_adc EXT5V_V` output, e.g. `EXT5V_V volt=4.9871V`.
pub fn parse_ext5v(text: &str) -> Option<f64> {
    let after = text.split("volt=").nth(1)?;
    let number: String = after
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == '.')
        .collect();
    number.parse().ok()
}

/// The kind field of a probe log line (`t=5ms ack ...` gives `ack`).
fn line_kind(line: &str) -> Option<&str> {
    line.split_whitespace().nth(1)
}

/// The last [`VERDICT_TAIL_BYTES`] of a file, without its first (cut) line
/// when the file was longer than that.
fn read_tail(path: &Path) -> Option<String> {
    let mut f = File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    let start = len.saturating_sub(VERDICT_TAIL_BYTES);
    f.seek(SeekFrom::Start(start)).ok()?;
    let mut buf = Vec::new();
    f.read_to_end(&mut buf).ok()?;
    let text = String::from_utf8_lossy(&buf).into_owned();
    if start == 0 {
        return Some(text);
    }
    Some(
        text.split_once('\n')
            .map_or(String::new(), |(_, rest)| rest.to_owned()),
    )
}

/// The previous run's verdict, from the tail of its log.
pub fn previous_run_verdict(log: &Path) -> String {
    let Some(text) = read_tail(log) else {
        return "no previous probe log".into();
    };
    let lines: Vec<&str> = text.lines().collect();
    let last_ack = lines.iter().rposition(|l| line_kind(l) == Some("ack"));
    let completed = lines
        .iter()
        .rposition(|l| line_kind(l) == Some("window-complete"));
    match (last_ack, completed) {
        (Some(a), Some(c)) if c > a => "previous run completed its power window".into(),
        (Some(_), _) => {
            "previous run ended INSIDE the power window: the car cut power at or after the role switch (VBUS dip)".into()
        }
        (None, _) => "previous run never reached the role switch".into(),
    }
}

/// Reads `vcgencmd` and EXT5V_V once. Missing tools are reported, not fatal.
fn sample_once() -> (String, Option<f64>) {
    let throttled = Command::new("vcgencmd")
        .arg("get_throttled")
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
        .unwrap_or_else(|_| "vcgencmd unavailable".into());
    let ext5v = Command::new("vcgencmd")
        .args(["pmic_read_adc", "EXT5V_V"])
        .output()
        .ok()
        .and_then(|o| parse_ext5v(&String::from_utf8_lossy(&o.stdout)));
    (throttled, ext5v)
}

/// Appends one line, fsynced, with the probe's monotonic stamp.
fn log_line(path: &Path, started: Instant, kind: &str, fields: &str) {
    let line = format!("t={}ms {kind} {fields}", started.elapsed().as_millis());
    if let Err(e) = fsutil::append_line_synced(path, &line) {
        tracing::warn!("probe: could not write {}: {e}", path.display());
    }
    tracing::info!("probe: {line}");
}

/// What the sampler measured over the window.
#[derive(Debug, Default, Clone, Copy)]
struct SamplerSummary {
    min: Option<f64>,
    samples: u64,
    mean_interval_ms: Option<f64>,
}

/// Samples power every `sample_ms` until `window`, on its own thread so that
/// the samples continue across the role flip.
fn spawn_sampler(
    path: std::path::PathBuf,
    started: Instant,
    sample_ms: u64,
    window: Duration,
) -> JoinHandle<SamplerSummary> {
    std::thread::spawn(move || {
        let mut summary = SamplerSummary::default();
        let deadline = Instant::now() + window;
        let mut first: Option<Instant> = None;
        let mut last: Option<Instant> = None;
        while Instant::now() < deadline {
            let (throttled, ext5v) = sample_once();
            let now = Instant::now();
            if first.is_none() {
                first = Some(now);
            }
            last = Some(now);
            summary.samples += 1;
            let shown = ext5v.map_or("unavailable".to_owned(), |v| format!("{v:.4}V"));
            if let Some(v) = ext5v {
                summary.min = Some(summary.min.map_or(v, |m: f64| m.min(v)));
            }
            log_line(
                &path,
                started,
                "sample",
                &format!("ext5v={shown} {throttled}"),
            );
            std::thread::sleep(Duration::from_millis(sample_ms.max(10)));
        }
        if let (Some(a), Some(b)) = (first, last)
            && summary.samples > 1
        {
            let gaps = (summary.samples - 1) as f64;
            summary.mean_interval_ms = Some(b.duration_since(a).as_secs_f64() * 1000.0 / gaps);
        }
        let mean = summary
            .mean_interval_ms
            .map_or("n/a".to_owned(), |m| format!("{m:.1}"));
        log_line(
            &path,
            started,
            "window-complete",
            &format!("samples={} mean_interval_ms={mean}", summary.samples),
        );
        summary
    })
}

/// Slice of the stop-aware sleeps.
const STOP_POLL: Duration = Duration::from_millis(50);

/// Sleeps for `total` in [`STOP_POLL`] slices. Returns `true` (early) when
/// the stop flag is raised.
fn sleep_unless_stopped(total: Duration, stop: &AtomicBool) -> bool {
    let deadline = Instant::now() + total;
    loop {
        if stop.load(Ordering::Relaxed) {
            return true;
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return false;
        }
        std::thread::sleep(left.min(STOP_POLL));
    }
}

/// Everything after the ACK: the optional flip to host and the car listing.
/// Errors are returned, and the caller still joins the sampler and tears down.
///
/// Without the switch the ep0 files in `ep0s` are left open: closing a
/// FunctionFS ep0 unbinds the gadget, and the point of that mode is to stay
/// on the bus as a device for the whole power window. With the switch they
/// are closed here, before the teardown.
#[allow(clippy::too_many_arguments)]
fn after_ack(
    usb: &carlink_core::config::UsbConfig,
    mode: ProbeMode,
    log: &Path,
    started: Instant,
    ep0s: &mut Vec<File>,
    udc: &str,
    at: Instant,
    window: Duration,
    stop: &AtomicBool,
    report: &mut ProbeReport,
) -> Result<(), UsbError> {
    if mode != ProbeMode::Switch {
        // The sampler runs the window; the device stays a device.
        return Ok(());
    }
    ep0s.clear();
    for err in gadget::teardown(usb) {
        log_line(log, started, "teardown", &err);
    }
    let knob = role::find_role_knob(usb, udc)?;
    std::thread::sleep(Duration::from_millis(usb.ack_to_host_delay_ms.min(2_000)));
    write_attr(&knob, "host")?;
    std::thread::sleep(Duration::from_millis(role::ROLE_SETTLE_MS));
    let back = read_optional(&knob).unwrap_or_else(|| "unreadable".into());
    log_line(
        log,
        started,
        "role",
        &format!("knob={} readback={back}", knob.display()),
    );

    let mut scanner = Scanner::new();
    let poll = Duration::from_millis(usb.car_enum_poll_ms.max(5));
    let deadline = Instant::now() + Duration::from_millis(usb.car_enum_timeout_ms);
    let found = loop {
        let hit = host::scan_once(udc, &mut scanner);
        for line in scanner.take_sightings() {
            log_line(log, started, "sighting", &line);
        }
        if let Some(c) = hit {
            break Some(c);
        }
        if Instant::now() >= deadline {
            break None;
        }
        if sleep_unless_stopped(poll, stop) {
            break None;
        }
    };
    let stopped = stop.load(Ordering::Relaxed);
    match found {
        Some(c) => {
            let line = host::describe(&c);
            log_line(log, started, "car", &line);
            for i in &c.interfaces {
                log_line(log, started, "car-if", &car::describe_interface(i));
            }
            report.car = Some(line);
        }
        None if stopped => log_line(log, started, "stopped", "stop requested during the scan"),
        None => log_line(
            log,
            started,
            "car",
            "not found within the enumeration timeout",
        ),
    }
    let remaining = window.saturating_sub(at.elapsed());
    sleep_unless_stopped(remaining, stop);
    Ok(())
}

/// Runs the probe. Blocking: the caller is the probe binary's `main`.
pub fn run(cfg: &Config, mode: ProbeMode, stop: &AtomicBool) -> Result<ProbeReport, UsbError> {
    let usb = &cfg.usb;
    let started = Instant::now();
    let log = usb.power.probe_log_path.clone();
    let previous_run = previous_run_verdict(&log);
    log_line(
        &log,
        started,
        "start",
        &format!("mode={mode:?} previous={previous_run:?}"),
    );

    for err in gadget::teardown(usb) {
        log_line(&log, started, "cleanup", &err);
    }
    role::ensure_autoprobe()?;
    let serial = identity::load_or_create(
        usb.identity.serial.as_deref(),
        usb.identity.serial_format,
        &usb.identity.serial_path,
    )?;
    let udc = gadget::discover_udc(usb)?;
    let mut quirk_cars = usb.car_device_ids.clone();
    if let Some(text) = read_optional(&driver::known_cars_path(usb)) {
        quirk_cars.extend(car::parse_known_cars(&text));
    }
    let quirks = role::apply_car_quirks(&quirk_cars)?;
    log_line(&log, started, "quirks", &format!("usbcore.quirks={quirks}"));
    match role::find_role_knob(usb, &udc).and_then(|k| role::ensure_device(&k)) {
        Ok(_) => {}
        Err(e) => log_line(&log, started, "warning", &format!("role knob: {e}")),
    }
    let mut ep0s = match gadget::build(usb, &serial, &udc) {
        Ok(v) => v,
        Err(e) => {
            gadget::teardown(usb);
            return Err(e);
        }
    };
    log_line(
        &log,
        started,
        "presented",
        &format!(
            "udc={udc} serial={serial} vid={:04x} pid={:04x} bcdDevice={:04x}",
            usb.identity.vendor_id, usb.identity.product_id, usb.identity.bcd_device
        ),
    );

    let sink_path = log.clone();
    let sink: LineSink = Arc::new(move |text: &str| {
        let line = format!("t={}ms ep0 {text}", started.elapsed().as_millis());
        if let Err(e) = fsutil::append_line_synced(&sink_path, &line) {
            tracing::warn!("probe: could not write {}: {e}", sink_path.display());
        }
    });
    let settings = Ep0Settings {
        hid_report: descriptors::hid_report_descriptor(),
        usbmux_mode_reply: usb.usbmux_mode_reply.clone(),
        hide_carplay: usb.hide_carplay,
        unknown_vendor_out: usb.unknown_vendor_out,
        role_switch_on_any_value: usb.role_switch_on_any_value,
        represent_grace_ms: usb.role_switch_grace_ms.max(500),
        represent_off_ms: usb.represent_off_ms,
        udc: udc.clone(),
        trace: true,
        sink: Some(sink),
        udc_states: None,
        represents: None,
    };
    let window = Duration::from_millis(usb.power.probe_window_ms);
    let mut report = ProbeReport {
        ack_ms: None,
        min_ext5v: None,
        dip: false,
        previous_run,
        car: None,
    };

    let outcome = match ffs::run(&ep0s, &settings, stop) {
        Ok(o) => o,
        Err(e) => {
            log_line(&log, started, "error", &e.to_string());
            gadget::teardown(usb);
            return Err(e);
        }
    };
    let Ep0Outcome::RoleSwitch { at } = outcome else {
        log_line(&log, started, "stopped", "no role switch before the stop");
        gadget::teardown(usb);
        return Ok(report);
    };
    report.ack_ms = Some(at.duration_since(started).as_millis());
    log_line(
        &log,
        started,
        "ack",
        "40 51 wValue=1 answered; role switch requested",
    );
    let sampler = spawn_sampler(log.clone(), started, usb.power.probe_sample_ms, window);

    let result = after_ack(
        usb,
        mode,
        &log,
        started,
        &mut ep0s,
        &udc,
        at,
        window,
        stop,
        &mut report,
    );
    // Cleanup runs whatever the flip did: join the sampler, put the controller
    // back to device, tear the gadget down.
    let summary = sampler.join().unwrap_or_default();
    // Without the switch the gadget stayed bound until here: the ep0 files
    // close only now, after the power window, and before the teardown.
    drop(ep0s);
    report.min_ext5v = summary.min;
    report.dip = summary.min.is_some_and(|v| v < DIP_THRESHOLD_V);
    if report.dip {
        log_line(
            &log,
            started,
            "verdict",
            "VBUS dip below 4.7 V during the window",
        );
    } else {
        log_line(
            &log,
            started,
            "verdict",
            "no VBUS dip below 4.7 V during the window (or EXT5V_V unavailable)",
        );
    }
    if mode == ProbeMode::Switch
        && let Ok(knob) = role::find_role_knob(usb, &udc)
        && let Err(e) = role::ensure_device(&knob)
    {
        log_line(&log, started, "warning", &format!("reset to device: {e}"));
    }
    for err in gadget::teardown(usb) {
        log_line(&log, started, "teardown", &err);
    }
    result?;
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stop_aware_sleep_returns_early_when_stopped() {
        let stop = AtomicBool::new(true);
        let t0 = Instant::now();
        assert!(sleep_unless_stopped(Duration::from_secs(20), &stop));
        assert!(t0.elapsed() < Duration::from_secs(1));
        let go = AtomicBool::new(false);
        assert!(!sleep_unless_stopped(Duration::from_millis(60), &go));
        assert!(!sleep_unless_stopped(Duration::ZERO, &go));
    }

    #[test]
    fn parses_pmic_output() {
        assert_eq!(parse_ext5v("EXT5V_V volt=4.9871V\n"), Some(4.9871));
        assert_eq!(parse_ext5v("garbage"), None);
    }

    #[test]
    fn verdict_reads_the_log_tail() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("probe.log");
        assert_eq!(previous_run_verdict(&p), "no previous probe log");
        std::fs::write(&p, "t=1ms start x\nt=5ms ack 40 51\nt=9ms sample y\n").unwrap();
        assert!(previous_run_verdict(&p).contains("INSIDE"));
        std::fs::write(&p, "t=5ms ack a\nt=9ms window-complete \n").unwrap();
        assert!(previous_run_verdict(&p).contains("completed"));
        std::fs::write(&p, "t=1ms start x\n").unwrap();
        assert!(previous_run_verdict(&p).contains("never reached"));
    }

    #[test]
    fn ep0_request_lines_do_not_count_as_the_ack() {
        // An answer of "-> ack" inside an ep0 line is not the role-switch ACK.
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("probe.log");
        std::fs::write(&p, "t=1ms ack 40 51\nt=2ms ep0 c1 -> ack (power_offer)\n").unwrap();
        assert!(previous_run_verdict(&p).contains("INSIDE"));
    }

    #[test]
    fn verdict_only_reads_the_tail_of_a_large_log() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("probe.log");
        let mut text = String::from("t=0ms ack old\n");
        text.push_str(&"t=1ms filler x\n".repeat(10_000));
        text.push_str("t=9ms window-complete \n");
        std::fs::write(&p, text).unwrap();
        // The ACK is outside the tail, so the verdict only sees the completion.
        assert_eq!(
            previous_run_verdict(&p),
            "previous run never reached the role switch"
        );
    }
}
