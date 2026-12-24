//! The `carlink-probe` run: presents the iPhone identity, logs the car's ep0
//! requests, ACKs the role switch, samples the Pi's power while VBUS may dip,
//! and optionally flips to host to list the car's interfaces (spec 01 section
//! 5.2 and spec 05 section 2, requirement R1).
//!
//! Every line is appended to `usb.power.probe_log_path` with an fsync, the ep0
//! requests included, so the evidence survives a brown-out. The line of the
//! role-switch request is on disk before the ACK goes out. At start the
//! previous run's log tail is read (see [`crate::probe_log`]): a role switch
//! without a `window-complete` means the last run died inside the power window,
//! which is the VBUS-dip verdict. SIGINT and SIGTERM stop the run cleanly.

#![allow(unsafe_code)]

use std::fs::File;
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
use crate::ffs::{self, Ep0Outcome, Ep0Settings, LineSink};
use crate::gadget;
use crate::host::{self, Scanner};
use crate::identity;
use crate::probe_log::{
    DIP_THRESHOLD_V, end_cut_line, interval_warning, parse_ext5v, power_verdict,
    previous_run_verdict,
};
pub use crate::probe_types::{ProbeMode, ProbeReport};
use crate::role;
use crate::sysfs::read_optional;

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

/// Every how many samples the throttle flags are read again. They latch in the
/// firmware, so the voltage gets the time instead.
const THROTTLED_EVERY: u64 = 10;

/// Runs `vcgencmd` and returns its output, `None` when it cannot run.
fn vcgencmd(args: &[&str]) -> Option<String> {
    let out = Command::new("vcgencmd").args(args).output().ok()?;
    Some(String::from_utf8_lossy(&out.stdout).trim().to_owned())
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
        let mut throttled = String::new();
        let interval = Duration::from_millis(sample_ms.max(1));
        while Instant::now() < deadline {
            let due = Instant::now() + interval;
            let ext5v = vcgencmd(&["pmic_read_adc", "EXT5V_V"]).and_then(|t| parse_ext5v(&t));
            let now = Instant::now();
            if first.is_none() {
                first = Some(now);
            }
            last = Some(now);
            // After the reading, so the first one is as early as it can be.
            if summary.samples.is_multiple_of(THROTTLED_EVERY) {
                throttled =
                    vcgencmd(&["get_throttled"]).unwrap_or_else(|| "vcgencmd unavailable".into());
            }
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
            std::thread::sleep(due.saturating_duration_since(Instant::now()));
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
        if let Some(w) = interval_warning(summary.mean_interval_ms, sample_ms) {
            log_line(&path, started, "warning", &w);
        }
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
    role::become_host(&knob)?;
    log_line(
        log,
        started,
        "role",
        &format!("knob={} {}", knob.display(), role::port_line(&knob)),
    );
    // The kernel turns the port power on about 60 ms after the mode changed.
    std::thread::sleep(Duration::from_millis(100));
    log_line(log, started, "port", &role::port_line(&knob));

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
            &format!(
                "not found within the enumeration timeout: {}",
                role::port_line(&knob)
            ),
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
    if let Err(e) = end_cut_line(&log) {
        tracing::warn!("probe: could not check {}: {e}", log.display());
    }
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
    if let Some(text) = read_optional(&usb.known_cars_path) {
        quirk_cars.extend(car::parse_known_cars(&text));
    }
    let quirks = role::apply_car_quirks(&quirk_cars)?;
    log_line(&log, started, "quirks", &format!("usbcore.quirks={quirks}"));
    match role::find_role_knob(usb, &udc).and_then(|k| role::ensure_device(&k)) {
        Ok(_) => {}
        Err(e) => {
            log_line(&log, started, "warning", &format!("role knob: {e}"));
            if role::find_role_knob(usb, &udc).is_ok_and(|k| role::is_host_now(&k)) {
                return Err(e);
            }
        }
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
        // The fsynced sink line of the request is already on disk by then.
        before_role_switch_ack: None,
        role_switch_abandoned: None,
    };
    let window = Duration::from_millis(usb.power.probe_window_ms);
    let mut report = ProbeReport {
        ack_ms: None,
        min_ext5v: None,
        dip: false,
        mean_interval_ms: None,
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
    // First the sampler: writing the `ack` line takes an fsync, and the dip is
    // expected right now.
    let sampler = spawn_sampler(log.clone(), started, usb.power.probe_sample_ms, window);
    report.ack_ms = Some(at.duration_since(started).as_millis());
    log_line(
        &log,
        started,
        "ack",
        "40 51 wValue=1 answered; role switch requested",
    );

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
    report.mean_interval_ms = summary.mean_interval_ms;
    report.dip = summary.min.is_some_and(|v| v < DIP_THRESHOLD_V);
    log_line(&log, started, "verdict", power_verdict(summary.min));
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

/// Bench test without a car: becomes host and device again, and returns what
/// the port looked like after each step.
pub fn role_test(usb: &carlink_core::config::UsbConfig) -> Result<Vec<String>, UsbError> {
    let udc = gadget::discover_udc(usb)?;
    let knob = role::find_role_knob(usb, &udc)?;
    let mut lines = vec![format!("before: {}", role::port_line(&knob))];
    let flipped = role::become_host(&knob);
    std::thread::sleep(Duration::from_millis(300));
    lines.push(format!("host:   {}", role::port_line(&knob)));
    role::revert_to_device(&knob)?;
    lines.push(format!("device: {}", role::port_line(&knob)));
    flipped.map(|()| lines)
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
}
