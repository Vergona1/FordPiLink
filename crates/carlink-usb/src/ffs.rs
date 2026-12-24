//! The device-phase ep0 loop (spec 01 sections 2, 3.5 and 2.4).
//!
//! One thread polls the four `ep0` descriptors. Each wake-up reads exactly one
//! 12-byte event from the descriptor that is ready, asks `ep0::classify` for the
//! answer and performs exactly the one syscall that answer needs on that same
//! descriptor. The loop returns when the car asks for the role switch (after the
//! status stage), or when asked to stop.
//!
//! Every log line is built once and handed to `tracing` and, when set, to the
//! [`Ep0Settings::sink`] (the probe writes it to its fsynced log).

#![allow(unsafe_code)]

use std::fs::File;
use std::io::ErrorKind;
use std::os::fd::{AsRawFd, RawFd};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::{Duration, Instant};

use carlink_core::config::UnknownRequestPolicy;
use tokio::sync::mpsc::UnboundedSender;

use crate::UsbError;
use crate::boot::represent_delay_ms;
use crate::ep0::{self, Answer, AnswerPolicy, Decision, EVENT_SIZE, Event, Setup};
use crate::gadget;
use crate::probe_log::{ROLE_SWITCH_CANCELLED, ROLE_SWITCH_SUFFIX};
use crate::sysfs::io_err;

/// How often the loop wakes up to check the UDC state (spec 01 section 3.5 rule 8).
const POLL_MS: i32 = 200;
/// Consecutive failed reads on one descriptor before the phase gives up.
const MAX_READ_FAILURES: u32 = 20;
/// Pause after a failed read, so a persistent error does not spin the thread.
const READ_FAILURE_PAUSE: Duration = Duration::from_millis(50);

/// What ended the device phase.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ep0Outcome {
    /// `40 51 wValue=1` was ACKed: switch to host now.
    RoleSwitch {
        /// The instant of the ACK, for the ACK-to-host latency log.
        at: Instant,
    },
    /// The stop flag was raised.
    Stopped,
}

/// Work that must be finished before the ACK of the role-switch request.
pub type BeforeAck = Arc<dyn Fn() + Send + Sync>;

/// Receives every log line of the device phase (the probe's fsynced log).
pub type LineSink = Arc<dyn Fn(&str) + Send + Sync>;

/// Settings of the device phase.
#[derive(Clone)]
pub struct Ep0Settings {
    /// The HID report descriptor served for `81 06 2200`.
    pub hid_report: Vec<u8>,
    /// Reply bytes for `C0 45`.
    pub usbmux_mode_reply: Vec<u8>,
    /// Answer `C0 53` with zeros.
    pub hide_carplay: bool,
    /// Unknown vendor OUT policy.
    pub unknown_vendor_out: UnknownRequestPolicy,
    /// Also switch on `40 51` with wValue 0 (every value switches).
    pub role_switch_on_any_value: bool,
    /// Grace before re-presenting after `configured` without `40 51`, ms.
    pub represent_grace_ms: u64,
    /// How long the gadget stays off the bus when re-presenting, ms.
    pub represent_off_ms: u64,
    /// The UDC whose state is watched.
    pub udc: String,
    /// Log every request (`usb.trace`).
    pub trace: bool,
    /// Also receives every line (ep0 requests and answers, FunctionFS events,
    /// UDC state changes, re-presentations).
    pub sink: Option<LineSink>,
    /// Receives each UDC state the device phase observes (`configured`, ...).
    pub udc_states: Option<UnboundedSender<String>>,
    /// Counts the re-presentations (the gadget was pulled off the bus because
    /// the car configured it but never asked for the role switch). Readable
    /// by the caller whatever way the phase ends, an error included.
    pub represents: Option<Arc<AtomicU32>>,
    /// Runs on the ep0 thread when the car asks for the role switch, after the
    /// request was logged and before it is ACKed. The car may cut VBUS as soon
    /// as it sees the ACK, so this is where the switch marker is written. The
    /// ACK follows whatever happens in here.
    pub before_role_switch_ack: Option<BeforeAck>,
    /// Runs on the ep0 thread when the car cancelled a role-switch request
    /// before its ACK and did not ask again: undoes `before_role_switch_ack`.
    pub role_switch_abandoned: Option<BeforeAck>,
}

/// Runs the device phase until the car asks for the role switch or `stop` is
/// raised. The `files` are the four ep0 descriptors, polled together.
pub fn run(
    files: &[File],
    settings: &Ep0Settings,
    stop: &AtomicBool,
) -> Result<Ep0Outcome, UsbError> {
    let started = Instant::now();
    let policy = AnswerPolicy {
        hide_carplay: settings.hide_carplay,
        usbmux_mode_reply: &settings.usbmux_mode_reply,
        unknown_vendor_out: settings.unknown_vendor_out,
        role_switch_on_any_value: settings.role_switch_on_any_value,
        hid_report: &settings.hid_report,
    };
    let mut last_state: Option<String> = None;
    let mut configured_since: Option<Instant> = None;
    let mut represent_attempt: u32 = 0;
    let mut last_check = Instant::now();
    let mut stay_requested = false;
    // The car cancelled its role-switch request before our ACK.
    let mut switch_cancelled = false;
    let mut read_failures = vec![0u32; files.len()];

    loop {
        if stop.load(Ordering::Relaxed) {
            return Ok(Ep0Outcome::Stopped);
        }
        let mut fds: Vec<libc::pollfd> = files
            .iter()
            .map(|f| libc::pollfd {
                fd: f.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            })
            .collect();
        // SAFETY: `fds` is a live slice of `pollfd` and its length is passed.
        let rc = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, POLL_MS) };
        if rc < 0 {
            let e = std::io::Error::last_os_error();
            if e.kind() == ErrorKind::Interrupted {
                continue;
            }
            return Err(io_err("poll ep0", e));
        }
        for (i, pfd) in fds.iter().enumerate() {
            if pfd.revents & libc::POLLNVAL != 0 {
                return Err(UsbError::Kernel(format!("ep0 {i} is invalid (POLLNVAL)")));
            }
            let wanted = libc::POLLIN | libc::POLLERR | libc::POLLHUP;
            if pfd.revents & wanted == 0 {
                continue;
            }
            let mut buf = [0u8; EVENT_SIZE];
            let n = match raw_read(files[i].as_raw_fd(), &mut buf) {
                Ok(0) => Err(std::io::Error::other("end of ep0 stream")),
                Ok(n) => Ok(n),
                Err(e) => Err(e),
            };
            let n = match n {
                Ok(n) => {
                    read_failures[i] = 0;
                    n
                }
                Err(e)
                    if matches!(
                        e.raw_os_error(),
                        Some(libc::EIDRM | libc::ESHUTDOWN | libc::EINTR)
                    ) =>
                {
                    // Host reset mid-transfer (spec 01 section 3.5 rule 7).
                    tracing::info!("usb: ep0 {i} read interrupted ({e}); host reset, continuing");
                    std::thread::sleep(READ_FAILURE_PAUSE);
                    continue;
                }
                Err(e) => {
                    read_failures[i] = read_failures[i].saturating_add(1);
                    tracing::warn!(
                        "usb: ep0 {i} read failed ({} in a row): {e}",
                        read_failures[i]
                    );
                    if read_failures[i] >= MAX_READ_FAILURES {
                        return Err(UsbError::Kernel(format!(
                            "ep0 {i}: {MAX_READ_FAILURES} failed reads in a row, last: {e}"
                        )));
                    }
                    std::thread::sleep(READ_FAILURE_PAUSE);
                    continue;
                }
            };
            match ep0::parse_event(&buf[..n]) {
                None => {}
                Some(Event::Other(kind)) => {
                    emit(
                        settings,
                        started,
                        &format!("FunctionFS event {}", event_name(kind)),
                    );
                }
                Some(Event::Setup(setup)) => {
                    let decision = ep0::classify(&setup, &policy);
                    let on_the_wire = ep0::carry_out(
                        &decision,
                        || log_request(settings, started, i, &setup, &decision),
                        settings.before_role_switch_ack.as_deref(),
                        || apply(files[i].as_raw_fd(), &setup, &decision.answer),
                    );
                    if decision.role_switch && on_the_wire {
                        return Ok(Ep0Outcome::RoleSwitch { at: Instant::now() });
                    }
                    if decision.role_switch {
                        // The car never saw an ACK, so it is still our host and
                        // may ask again.
                        switch_cancelled = true;
                        emit(settings, started, ROLE_SWITCH_CANCELLED);
                    }
                    if decision.stay_device && !stay_requested {
                        stay_requested = true;
                        emit(
                            settings,
                            started,
                            "car asked to stay a device; no re-presentation until it leaves configured",
                        );
                    }
                }
            }
        }

        if last_check.elapsed() >= Duration::from_millis(POLL_MS as u64) {
            last_check = Instant::now();
            let state = gadget::udc_state(&settings.udc);
            if state != last_state {
                let speed = gadget::udc_speed(&settings.udc);
                emit(
                    settings,
                    started,
                    &format!(
                        "UDC {} state {:?} -> {:?} (speed {:?})",
                        settings.udc, last_state, state, speed
                    ),
                );
                if let Some(tx) = &settings.udc_states {
                    let _ = tx.send(state.clone().unwrap_or_else(|| "unreadable".into()));
                }
                if state.as_deref() == Some("configured") {
                    configured_since = Some(Instant::now());
                    if speed.as_deref() != Some("high-speed") {
                        tracing::warn!(
                            "usb: the car configured us at {speed:?}, not high-speed; it will not send the role switch at full speed"
                        );
                    }
                } else {
                    configured_since = None;
                    stay_requested = false;
                }
                last_state = state;
            }
            if let Some(since) = configured_since
                && !stay_requested
            {
                let wait = represent_delay_ms(settings.represent_grace_ms, represent_attempt);
                if since.elapsed() >= Duration::from_millis(wait) {
                    emit(
                        settings,
                        started,
                        &format!(
                            "configured for {wait} ms with no role-switch request; re-presenting (attempt {})",
                            represent_attempt + 1
                        ),
                    );
                    if std::mem::take(&mut switch_cancelled)
                        && let Some(hook) = &settings.role_switch_abandoned
                    {
                        hook();
                    }
                    gadget::set_soft_connect(&settings.udc, false)?;
                    if let Some(counter) = &settings.represents {
                        counter.fetch_add(1, Ordering::Relaxed);
                    }
                    std::thread::sleep(Duration::from_millis(settings.represent_off_ms));
                    gadget::set_soft_connect(&settings.udc, true)?;
                    represent_attempt = represent_attempt.saturating_add(1);
                    configured_since = None;
                    last_state = None;
                }
            }
        }
    }
}

/// Sends one line to `tracing` and to the sink, with the device-phase stamp.
fn emit(settings: &Ep0Settings, started: Instant, text: &str) {
    tracing::info!("usb: t=+{}ms {text}", started.elapsed().as_millis());
    if let Some(sink) = &settings.sink {
        sink(text);
    }
}

fn event_name(kind: u8) -> &'static str {
    match kind {
        ep0::EV_BIND => "BIND",
        ep0::EV_UNBIND => "UNBIND",
        ep0::EV_ENABLE => "ENABLE",
        ep0::EV_DISABLE => "DISABLE",
        ep0::EV_SUSPEND => "SUSPEND",
        ep0::EV_RESUME => "RESUME",
        _ => "UNKNOWN",
    }
}

fn log_request(settings: &Ep0Settings, started: Instant, instance: usize, s: &Setup, d: &Decision) {
    if !settings.trace && !d.role_switch && settings.sink.is_none() {
        return;
    }
    let answer = match &d.answer {
        Answer::Data(b) => format!("data[{}]", b.len()),
        Answer::Ack => "ack".to_owned(),
        Answer::Stall => "stall".to_owned(),
    };
    let text = format!(
        "c{} bm={:02x} req={:02x} wValue={:04x} wIndex={:04x} wLength={} -> {} ({}){}",
        instance + 1,
        s.request_type,
        s.request,
        s.value,
        s.index,
        s.length,
        answer,
        d.label,
        if d.role_switch {
            format!(" {ROLE_SWITCH_SUFFIX}")
        } else {
            String::new()
        }
    );
    emit(settings, started, &text);
}

/// `read(2)` on a raw descriptor into `buf`.
fn raw_read(fd: RawFd, buf: &mut [u8]) -> std::io::Result<usize> {
    // SAFETY: `buf` is a valid writable slice of exactly `buf.len()` bytes.
    let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
    if n < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(n as usize)
    }
}

/// `write(2)` of `bytes` to a raw descriptor; an empty slice is a real
/// zero-length write, which the status stage needs.
fn raw_write(fd: RawFd, bytes: &[u8]) -> std::io::Result<usize> {
    // SAFETY: `bytes` is a valid readable slice of exactly `bytes.len()` bytes.
    let n = unsafe { libc::write(fd, bytes.as_ptr().cast(), bytes.len()) };
    if n < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(n as usize)
    }
}

/// Performs the single syscall the answer calls for, on the descriptor the
/// event came from. Errors are logged, not fatal: the car decides what next.
/// Returns `false` when the car had already cancelled the request (`EIDRM`: a
/// bus reset or a newer request came first), so it saw no answer.
fn apply(fd: RawFd, s: &Setup, answer: &Answer) -> bool {
    let result = match (answer, s.is_in()) {
        (Answer::Data(bytes), _) => raw_write(fd, bytes),
        (Answer::Ack, true) => raw_write(fd, &[]),
        (Answer::Ack, false) => {
            let mut buf = vec![0u8; s.length as usize];
            let read = raw_read(fd, &mut buf);
            // What the car says over HID before it asks for the role switch.
            if let Ok(n) = read
                && n > 0
            {
                tracing::info!(
                    "usb: req {:02x} carried {:02x?}",
                    s.request,
                    &buf[..n.min(64)]
                );
            }
            read
        }
        (Answer::Stall, true) => {
            let mut buf = vec![0u8; (s.length as usize).max(1)];
            raw_read(fd, &mut buf)
        }
        (Answer::Stall, false) => raw_write(fd, &[]),
    };
    match result {
        Ok(_) => true,
        // The kernel halts ep0 on a wrong-direction transfer (spec 01 section 3.5 rule 5).
        Err(e) if e.raw_os_error() == Some(libc::EL2HLT) => true,
        Err(e) => {
            tracing::warn!("usb: ep0 answer failed for req {:02x}: {e}", s.request);
            e.raw_os_error() != Some(libc::EIDRM)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_names_cover_spec_types() {
        assert_eq!(event_name(ep0::EV_SUSPEND), "SUSPEND");
        assert_eq!(event_name(99), "UNKNOWN");
    }

    #[test]
    fn raw_write_of_nothing_is_a_real_zero_length_call() {
        // A pipe accepts a zero-length write as a successful no-op.
        let mut fds = [0 as libc::c_int; 2];
        // SAFETY: `fds` has room for the two descriptors pipe(2) returns.
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        assert_eq!(raw_write(fds[1], &[]).unwrap(), 0);
        // SAFETY: both descriptors were returned by pipe(2) above and are closed once.
        unsafe {
            libc::close(fds[0]);
            libc::close(fds[1]);
        }
    }
}
