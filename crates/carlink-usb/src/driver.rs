//! The attempt loop of spec 01 section 6: present, wait for the role switch,
//! become host, hand the session out, wait for it to end, revert, wait, repeat.
//!
//! The device phase blocks in a dedicated thread (`ffs::run`). The other file,
//! sysfs and configfs work (gadget build and teardown, serial, UDC and
//! role-knob lookup, role writes, clearing the switch marker, the known-car
//! list, and in `host` the scans for the car and the TAP set-up) runs on
//! blocking threads. What stays on the async runtime is short: the TAP frame
//! reads and writes, which never block, and one `exists()` on the car's sysfs
//! directory every half second.
//!
//! The boot-loop guard (spec 01 section 9 and `boot`) runs before every
//! presentation. Its marker is written on the ep0 thread before the ACK of
//! `40 51`, because the car may cut VBUS as soon as it sees the ACK.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::{Duration, Instant};

use carlink_core::CoreEvent;
use carlink_core::config::{Config, PowerSupply, UsbConfig};
use carlink_core::event::{EventBus, LinkPhase, LinkStatus, ToastLevel};
use carlink_core::shutdown::Shutdown;
use tokio::sync::mpsc;

use crate::boot::{self, StartupCheck, SwitchMarker, UsbPhase, car_saw_failure};
use crate::car::{self, SEED_CAR};
use crate::descriptors;
use crate::ffs::{self, BeforeAck, Ep0Outcome, Ep0Settings};
use crate::gadget;
use crate::host::{self, Scanner};
use crate::identity;
use crate::role;
use crate::sysfs::{blocking, read_optional};
use crate::{HostEnd, HostSession, TAP_MAC, UsbError};

/// Lowest grace before re-presenting (spec 01 section 2.4).
const MIN_GRACE_MS: u64 = 500;
/// Largest ACK-to-host delay (spec 01 section 4.1).
const MAX_ACK_DELAY_MS: u64 = 2_000;
/// Longest a device should take to complete a request without a data stage
/// (USB 2.0 section 9.2.6.4). A slower marker write is logged as a warning.
const ACK_BUDGET: Duration = Duration::from_millis(50);

/// What one attempt came to.
enum AttemptEnd {
    /// Shutdown was requested.
    Shutdown,
    /// The attempt is over without an error; spacing follows.
    Retry {
        /// The session reached the hand-off to the daemon.
        host_was_up: bool,
        /// The car watched this attempt fail (see [`boot::car_saw_failure`]).
        car_saw_failure: bool,
    },
}

/// An attempt that ended with an error.
struct AttemptFailure {
    error: UsbError,
    /// The car watched this attempt fail (see [`boot::car_saw_failure`]).
    car_saw_failure: bool,
}

/// Publishes a USB phase change on the event bus.
fn publish(events: &EventBus, phase: LinkPhase, detail: Option<String>, attempt: u32) {
    events.publish(CoreEvent::Link(LinkStatus {
        phase,
        detail,
        attempt,
    }));
}

/// How long the start of the daemon waits for the kernel's USB controller.
const CONTROLLER_BUDGET: Duration = Duration::from_secs(10);

/// Pause before the next try after `brownout_loop_limit` power cuts in a row.
/// Short: a crash of ours can look like a power cut, and until the pause is over
/// the car sees no phone.
const BROWNOUT_PAUSE: Duration = Duration::from_secs(5);

/// Waits `ms` or until shutdown. Returns `true` when shutdown fired.
async fn pause(shutdown: &mut Shutdown, ms: u64) -> bool {
    tokio::select! {
        () = tokio::time::sleep(Duration::from_millis(ms)) => false,
        () = shutdown.wait() => true,
    }
}

/// Runs the gadget teardown on a blocking thread; returns what it collected.
async fn teardown_blocking(usb: &UsbConfig) -> Vec<String> {
    let usb = usb.clone();
    tokio::task::spawn_blocking(move || gadget::teardown(&usb))
        .await
        .unwrap_or_else(|e| vec![format!("teardown task: {e}")])
}

/// The known cars from the persisted list (empty when there is none; spec 01
/// section 4.4).
fn load_known_cars(usb: &UsbConfig) -> Vec<(u16, u16)> {
    read_optional(&usb.known_cars_path)
        .map(|t| car::parse_known_cars(&t))
        .unwrap_or_default()
}

/// Writes `device` to the knob on a blocking thread; a failure is logged.
async fn revert_blocking(knob: &Path) {
    let path = knob.to_path_buf();
    match blocking("role revert", move || role::revert_to_device(&path)).await {
        Ok(Ok(())) => {}
        Ok(Err(e)) | Err(e) => tracing::warn!("usb: revert to device failed: {e}"),
    }
}

/// Start-up and shutdown role reset on a blocking thread; a failure is logged.
async fn reset_role_blocking(usb: &UsbConfig, when: &str) {
    let cfg = usb.clone();
    match blocking("role reset", move || {
        role::revert_to_device_if_present(&cfg)
    })
    .await
    {
        Ok(Ok(())) => {}
        Ok(Err(e)) | Err(e) => tracing::warn!("usb: {when} role reset: {e}"),
    }
}

/// The hook that writes the switch marker before the role switch is ACKed. A
/// marker that cannot be written does not stop the switch: the car asked for it
/// (spec 01 section 3.5 rule 9).
fn marker_hook(marker: Arc<SwitchMarker>) -> BeforeAck {
    Arc::new(move || match marker.arm() {
        Ok(None) => tracing::info!("usb: switch marker already on disk; answering at once"),
        Ok(Some(took)) if took > ACK_BUDGET => tracing::warn!(
            "usb: switch marker written before the ACK in {} ms; the car waited that long for its ACK",
            took.as_millis()
        ),
        Ok(Some(took)) => tracing::info!(
            "usb: switch marker written before the ACK in {} ms",
            took.as_millis()
        ),
        Err(e) => tracing::error!(
            "usb: boot-loop guard is not armed: could not write the switch marker {}: {e}",
            marker.path().display()
        ),
    })
}

/// Removes the marker this device phase wrote, if any. Blocking.
fn disarm(marker: &SwitchMarker) {
    if let Err(e) = marker.disarm() {
        tracing::warn!("usb: could not clear the switch marker: {e}");
    }
}

/// Removes the switch marker (the host phase is up, or the switch was undone
/// or never started). Runs on a blocking thread.
async fn clear_marker(usb: &UsbConfig) {
    let path = usb.power.switch_marker_path.clone();
    let removed = blocking("switch marker", move || {
        std::fs::remove_file(&path)?;
        boot::sync_removal(&path);
        Ok::<(), std::io::Error>(())
    })
    .await;
    match removed {
        Ok(Ok(())) => {}
        Ok(Err(e)) if e.kind() == std::io::ErrorKind::NotFound => {}
        Ok(Err(e)) => tracing::warn!("usb: could not clear the switch marker: {e}"),
        Err(e) => tracing::warn!("usb: could not clear the switch marker: {e}"),
    }
}

/// Undoes a role switch that did not lead to a session: marker gone, role back
/// to device. In this order, because a car may cut the power when its host goes.
async fn undo_switch(usb: &UsbConfig, knob: &Path) {
    clear_marker(usb).await;
    revert_blocking(knob).await;
}

/// Remembers a newly seen car, so the next attempt carries its quirk.
/// Blocking (an fsynced write): call it from a blocking thread.
fn remember_car(usb: &UsbConfig, vid: u16, pid: u16) {
    let path = &usb.known_cars_path;
    let mut known = load_known_cars(usb);
    if (vid, pid) == SEED_CAR || known.contains(&(vid, pid)) {
        return;
    }
    known.push((vid, pid));
    match carlink_core::fsutil::write_atomic(path, car::serialize_known_cars(&known).as_bytes()) {
        Ok(()) => tracing::info!(
            "usb: car {vid:04x}:{pid:04x} remembered in {}; the next attempt carries the ak quirk",
            path.display()
        ),
        Err(e) => tracing::warn!("usb: could not remember car {vid:04x}:{pid:04x}: {e}"),
    }
}

/// The UDC and its role knob, resolved before presenting.
struct Controller {
    udc: String,
    knob: PathBuf,
}

/// Why the controller could not be prepared.
enum PrepareError {
    /// No UDC.
    Udc(UsbError),
    /// The UDC has no usable role knob: the flip could never happen.
    Knob(UsbError),
    /// The controller stays host: a gadget bound now would never show up.
    StillHost(UsbError),
}

/// Finds the UDC and its role knob and puts the controller in device role
/// (it must be a device before the gadget binds). Blocking.
fn prepare_controller(usb: &UsbConfig) -> Result<(Controller, Option<UsbError>), PrepareError> {
    let udc = gadget::discover_udc(usb).map_err(PrepareError::Udc)?;
    let knob = role::find_role_knob(usb, &udc).map_err(PrepareError::Knob)?;
    let device_error = match role::ensure_device(&knob) {
        Err(e) if role::is_host_now(&knob) => return Err(PrepareError::StillHost(e)),
        other => other.err(),
    };
    Ok((Controller { udc, knob }, device_error))
}

/// Runs attempts until shutdown.
pub async fn run(
    cfg: Arc<Config>,
    events: EventBus,
    sessions: mpsc::Sender<HostSession>,
    mut shutdown: Shutdown,
) -> Result<(), UsbError> {
    let usb = cfg.usb.clone();
    if !usb.enabled {
        publish(
            &events,
            LinkPhase::Idle,
            Some("USB link disabled (usb.enabled = false)".into()),
            0,
        );
        shutdown.wait().await;
        return Ok(());
    }
    let controller = || gadget::udc_present(&usb);
    if !boot::wait_ready(controller, CONTROLLER_BUDGET, &mut shutdown).await {
        return Ok(());
    }
    let mut attempt: u32 = 0;
    let mut previous_failed = false;
    let mut overlay_warned = false;
    match blocking("autoprobe", role::ensure_autoprobe).await {
        Ok(Ok(())) => {}
        Ok(Err(e)) | Err(e) => tracing::warn!("usb: could not force drivers_autoprobe on: {e}"),
    }
    for err in teardown_blocking(&usb).await {
        tracing::warn!("usb: start-up cleanup: {err}");
    }
    reset_role_blocking(&usb, "start-up").await;

    loop {
        if shutdown.is_triggered() {
            break;
        }
        attempt += 1;

        let marker_path = usb.power.switch_marker_path.clone();
        let read_path = marker_path.clone();
        let marker = blocking("switch marker", move || read_optional(&read_path))
            .await
            .unwrap_or_else(|e| {
                tracing::warn!("usb: could not read the switch marker: {e}");
                None
            });
        let startup_count = match boot::startup_check(
            marker.as_deref(),
            usb.power.brownout_loop_limit,
        ) {
            StartupCheck::LoopDetected { count } if usb.power.supply == PowerSupply::CarVbus => {
                let text = format!(
                    "the car cut power at the role switch {count} times in a row; hold-up hardware or a separate 5 V feed is needed (usb.power.supply). Trying again in {} s",
                    BROWNOUT_PAUSE.as_secs()
                );
                tracing::error!("usb: brown-out loop: {text}");
                publish(&events, LinkPhase::Backoff, Some(text), attempt);
                events.toast(
                    ToastLevel::Error,
                    "Car cut USB power at the role switch: hold-up hardware or a separate 5 V feed is needed",
                );
                // Never give up, nobody is there to press a button. The pause
                // keeps the Pi from doing nothing but losing power, and leaves
                // time to log in.
                if pause(&mut shutdown, BROWNOUT_PAUSE.as_millis() as u64).await {
                    break;
                }
                count
            }
            StartupCheck::LoopDetected { count } => {
                tracing::warn!(
                    "usb: {count} brown-outs in a row, but usb.power.supply = {:?} has a bridge; presenting again",
                    usb.power.supply
                );
                count
            }
            StartupCheck::Retry { count } => {
                tracing::warn!("usb: previous run died during the role switch ({count} in a row)");
                count
            }
            StartupCheck::Clean => 0,
        };

        let serial_usb = usb.clone();
        let serial = blocking("serial", move || {
            attempt_serial(&serial_usb, previous_failed)
        })
        .await
        .and_then(|r| r);
        let serial = match serial {
            Ok(s) => s,
            Err(e) => {
                tracing::error!("usb: serial: {e}");
                publish(&events, LinkPhase::Backoff, Some(e.to_string()), attempt);
                if pause(&mut shutdown, usb.attempt_spacing_ms).await {
                    break;
                }
                continue;
            }
        };

        let quirk_usb = usb.clone();
        let quirks = blocking("quirk", move || {
            let mut cars = quirk_usb.car_device_ids.clone();
            cars.extend(load_known_cars(&quirk_usb));
            role::apply_car_quirks(&cars)
        })
        .await;
        match quirks {
            Ok(Ok(_)) => {}
            Ok(Err(e)) | Err(e) => tracing::warn!("usb: usbcore quirks not applied: {e}"),
        }

        // The UDC and the role knob are resolved once, here; the flip reuses
        // the knob. The controller must be a device before the gadget binds.
        let prep_usb = usb.clone();
        let prepared = blocking("controller", move || prepare_controller(&prep_usb)).await;
        let controller = match prepared {
            Ok(Ok((controller, device_error))) => {
                if let Some(e) = device_error
                    && !overlay_warned
                {
                    tracing::warn!(
                        "usb: the role knob {} did not take \"device\" ({e}); the custom dwc2 overlay deploy/overlays/carlink-dwc2.dts is probably missing",
                        controller.knob.display()
                    );
                    overlay_warned = true;
                }
                controller
            }
            Ok(Err(reason)) => {
                // Local failures: the car saw nothing, so nothing is presented
                // and the serial is left alone.
                let e = match reason {
                    PrepareError::Udc(e) | PrepareError::StillHost(e) => e,
                    PrepareError::Knob(e) => {
                        if !overlay_warned {
                            tracing::warn!(
                                "usb: no role knob; the custom dwc2 overlay deploy/overlays/carlink-dwc2.dts is probably missing. Not presenting: the role switch could not be done"
                            );
                            overlay_warned = true;
                        }
                        e
                    }
                };
                tracing::error!("usb: {e}");
                publish(&events, LinkPhase::Backoff, Some(e.to_string()), attempt);
                if pause(&mut shutdown, usb.attempt_spacing_ms).await {
                    break;
                }
                continue;
            }
            Err(e) => {
                tracing::error!("usb: {e}");
                publish(&events, LinkPhase::Backoff, Some(e.to_string()), attempt);
                if pause(&mut shutdown, usb.attempt_spacing_ms).await {
                    break;
                }
                continue;
            }
        };

        let end = match attempt_once(
            &usb,
            &events,
            &mut shutdown,
            &sessions,
            &serial,
            &controller,
            attempt,
            startup_count,
        )
        .await
        {
            Ok(end) => end,
            Err(failure) => {
                tracing::error!(
                    "usb: attempt {attempt} failed ({}): {}",
                    if failure.car_saw_failure {
                        "the car saw it"
                    } else {
                        "locally, the car saw nothing"
                    },
                    failure.error
                );
                publish(
                    &events,
                    LinkPhase::Backoff,
                    Some(failure.error.to_string()),
                    attempt,
                );
                AttemptEnd::Retry {
                    host_was_up: false,
                    car_saw_failure: failure.car_saw_failure,
                }
            }
        };
        for err in teardown_blocking(&usb).await {
            tracing::warn!("usb: teardown: {err}");
        }
        match end {
            AttemptEnd::Shutdown => break,
            // Only a failure the car watched rotates the serial (when that is
            // configured); a session that reached the hand-off and a purely
            // local failure keep it (spec 01 section 1.2).
            AttemptEnd::Retry {
                host_was_up,
                car_saw_failure,
            } => {
                tracing::debug!(
                    "usb: attempt {attempt} over (host phase up: {host_was_up}, car saw a failure: {car_saw_failure})"
                );
                previous_failed = car_saw_failure;
            }
        }
        publish(
            &events,
            LinkPhase::Backoff,
            Some("waiting before the next attempt".into()),
            attempt,
        );
        if pause(&mut shutdown, usb.attempt_spacing_ms).await {
            break;
        }
        if sessions.is_closed() {
            break;
        }
    }
    for err in teardown_blocking(&usb).await {
        tracing::warn!("usb: shutdown teardown: {err}");
    }
    reset_role_blocking(&usb, "shutdown").await;
    Ok(())
}

/// The USB serial for this attempt (rotated after a failure when configured).
/// Blocking (fsynced write, `/dev/urandom`).
fn attempt_serial(usb: &UsbConfig, previous_failed: bool) -> Result<String, UsbError> {
    let path = &usb.identity.serial_path;
    if previous_failed && usb.identity.rotate_serial_on_failure && usb.identity.serial.is_none() {
        return identity::rotate_with(usb.identity.serial_format, path, &mut identity::os_random);
    }
    identity::load_or_create(
        usb.identity.serial.as_deref(),
        usb.identity.serial_format,
        path,
    )
}

/// How the device phase ended.
enum DeviceEnd {
    /// Shutdown was requested.
    Shutdown,
    /// The car ACK-reached the role switch at this instant.
    RoleSwitch(Instant),
}

/// Presents the gadget and answers the car until it asks for the role switch.
/// On `RoleSwitch` the switch marker is on disk; on any other end it is gone
/// if this attempt wrote it. A marker from an earlier start is left alone
/// then: no flip has shown since that the power holds.
#[allow(clippy::too_many_arguments)]
async fn device_phase(
    usb: &UsbConfig,
    events: &EventBus,
    shutdown: &Shutdown,
    serial: &str,
    udc: &str,
    attempt: u32,
    startup_count: u32,
    represents: &Arc<AtomicU32>,
) -> Result<DeviceEnd, UsbError> {
    let build_usb = usb.clone();
    let build_serial = serial.to_owned();
    let build_udc = udc.to_owned();
    let ep0s = blocking("gadget build", move || {
        gadget::build(&build_usb, &build_serial, &build_udc)
    })
    .await??;
    publish(events, LinkPhase::GadgetPresented, None, attempt);
    tracing::info!("usb: gadget presented on {udc} (serial {serial}); waiting for the car");

    let marker = Arc::new(SwitchMarker::new(
        usb.power.switch_marker_path.clone(),
        startup_count,
    ));
    let abandoned = Arc::clone(&marker);
    let (state_tx, mut state_rx) = mpsc::unbounded_channel::<String>();
    let settings = Ep0Settings {
        hid_report: descriptors::hid_report_descriptor(),
        usbmux_mode_reply: usb.usbmux_mode_reply.clone(),
        hide_carplay: usb.hide_carplay,
        unknown_vendor_out: usb.unknown_vendor_out,
        role_switch_on_any_value: usb.role_switch_on_any_value,
        represent_grace_ms: usb.role_switch_grace_ms.max(MIN_GRACE_MS),
        represent_off_ms: usb.represent_off_ms,
        udc: udc.to_owned(),
        trace: usb.trace,
        sink: None,
        udc_states: Some(state_tx),
        represents: Some(Arc::clone(represents)),
        before_role_switch_ack: Some(marker_hook(Arc::clone(&marker))),
        role_switch_abandoned: Some(Arc::new(move || disarm(&abandoned))),
    };
    let stop = Arc::new(AtomicBool::new(false));
    let stop_for_task = Arc::clone(&stop);
    let mut watcher = shutdown.clone();
    let watch_task = tokio::spawn(async move {
        watcher.wait().await;
        stop_for_task.store(true, Ordering::Relaxed);
    });
    let mut ep0_thread = tokio::task::spawn_blocking(move || {
        let r = ffs::run(&ep0s, &settings, &stop);
        // The ep0 files close here, on the blocking thread.
        drop(ep0s);
        r
    });
    let joined = loop {
        tokio::select! {
            Some(state) = state_rx.recv() => {
                if state == "configured" {
                    tracing::info!("usb: gadget configured by the car");
                    publish(
                        events,
                        LinkPhase::GadgetConfigured,
                        Some(format!("UDC {udc} configured by the car")),
                        attempt,
                    );
                }
            }
            res = &mut ep0_thread => break res,
        }
    };
    watch_task.abort();
    let outcome = joined
        .map_err(|e| UsbError::Kernel(format!("device phase thread: {e}")))
        .and_then(|r| r);
    if !matches!(outcome, Ok(Ep0Outcome::RoleSwitch { .. }))
        && let Err(e) = blocking("switch marker", move || disarm(&marker)).await
    {
        tracing::warn!("usb: could not clear the switch marker: {e}");
    }
    Ok(match outcome? {
        Ep0Outcome::Stopped => DeviceEnd::Shutdown,
        Ep0Outcome::RoleSwitch { at } => DeviceEnd::RoleSwitch(at),
    })
}

/// One full attempt: present, device phase, role switch, host phase.
#[allow(clippy::too_many_arguments)]
async fn attempt_once(
    usb: &UsbConfig,
    events: &EventBus,
    shutdown: &mut Shutdown,
    sessions: &mpsc::Sender<HostSession>,
    serial: &str,
    controller: &Controller,
    attempt: u32,
    startup_count: u32,
) -> Result<AttemptEnd, AttemptFailure> {
    let udc = controller.udc.as_str();
    let represents = Arc::new(AtomicU32::new(0));
    let device = device_phase(
        usb,
        events,
        shutdown,
        serial,
        udc,
        attempt,
        startup_count,
        &represents,
    )
    .await;
    let represented = represents.load(Ordering::Relaxed);
    let at = match device {
        Ok(DeviceEnd::Shutdown) => return Ok(AttemptEnd::Shutdown),
        Ok(DeviceEnd::RoleSwitch(at)) => at,
        // Before the role switch: the car saw a failure only if the gadget
        // had been re-presented to it.
        Err(error) => {
            return Err(AttemptFailure {
                error,
                car_saw_failure: car_saw_failure(false, represented, false),
            });
        }
    };
    // From here on the car has ACK-reached the role switch.
    match switch_and_host(usb, events, shutdown, sessions, controller, attempt, at).await {
        Ok(AttemptEnd::Retry { host_was_up, .. }) => Ok(AttemptEnd::Retry {
            host_was_up,
            car_saw_failure: car_saw_failure(true, represented, host_was_up),
        }),
        Ok(AttemptEnd::Shutdown) => Ok(AttemptEnd::Shutdown),
        Err(error) => Err(AttemptFailure {
            error,
            car_saw_failure: car_saw_failure(true, represented, false),
        }),
    }
}

/// Everything after the car's ACK (the switch marker is on disk): teardown, the
/// flip to host, the claim of the car, the hand-off and the wait for the
/// session's end.
#[allow(clippy::too_many_arguments)]
async fn switch_and_host(
    usb: &UsbConfig,
    events: &EventBus,
    shutdown: &mut Shutdown,
    sessions: &mpsc::Sender<HostSession>,
    controller: &Controller,
    attempt: u32,
    at: Instant,
) -> Result<AttemptEnd, UsbError> {
    let udc = controller.udc.as_str();
    let knob = controller.knob.as_path();

    // Role switch (spec 01 section 4.2): the teardown happens right after the
    // ACK; the ACK-to-host delay is measured from the ACK; then the role flips.
    publish(
        events,
        LinkPhase::RoleSwitching,
        Some("car requested the role switch".into()),
        attempt,
    );
    let flip_usb = usb.clone();
    let flipped = blocking("role switch", move || {
        let errors = gadget::teardown(&flip_usb);
        let warning = role::ncm_module_warning(flip_usb.ncm, role::cdc_ncm_loaded());
        (errors, warning)
    })
    .await;
    let (flip_errors, ncm_warning) = match flipped {
        Ok(v) => v,
        Err(e) => {
            clear_marker(usb).await;
            return Err(e);
        }
    };
    for e in flip_errors {
        tracing::warn!("usb: teardown before the flip: {e}");
    }
    let delay = Duration::from_millis(usb.ack_to_host_delay_ms.min(MAX_ACK_DELAY_MS));
    let wait = delay.saturating_sub(at.elapsed());
    if !wait.is_zero() && pause(shutdown, wait.as_millis() as u64).await {
        // A clean stop is not a brown-out: do not leave the marker behind.
        clear_marker(usb).await;
        return Ok(AttemptEnd::Shutdown);
    }
    if let Some(w) = ncm_warning {
        tracing::warn!("{w}");
    }
    if let Err(e) = role::become_host_async(knob).await {
        undo_switch(usb, knob).await;
        return Err(e);
    }
    tracing::info!(
        "usb: role := host after {} ms from the ACK (teardown included)",
        at.elapsed().as_millis()
    );

    // Host phase (spec 01 section 5). Both waits give way to shutdown, so a
    // stop during enumeration still reverts the role.
    let mut scanner = Scanner::new();
    let found = tokio::select! {
        found = host::wait_for_car(
            usb,
            udc,
            Duration::from_millis(usb.car_enum_timeout_ms),
            &mut scanner,
        ) => found,
        () = shutdown.wait() => {
            undo_switch(usb, knob).await;
            return Ok(AttemptEnd::Shutdown);
        }
    };
    let candidate = match found {
        Ok(c) => c,
        Err(e) => {
            let path = knob.to_path_buf();
            if let Ok(port) = blocking("port state", move || role::port_line(&path)).await {
                tracing::warn!("usb: no car on the bus: {port}");
            }
            undo_switch(usb, knob).await;
            return Err(e);
        }
    };
    tracing::info!("usb: car found: {}", host::describe(&candidate));
    // The power held through the switch. Not awaited: the car is waiting.
    let marker_usb = usb.clone();
    let cleared = tokio::spawn(async move { clear_marker(&marker_usb).await });
    let (car_vid, car_pid) = (candidate.vid, candidate.pid);
    let supervisor_stop = shutdown.clone();
    let opened = tokio::select! {
        opened = host::open(usb, candidate, udc, &usb.tap_name, TAP_MAC, supervisor_stop) => opened,
        () = shutdown.wait() => {
            undo_switch(usb, knob).await;
            return Ok(AttemptEnd::Shutdown);
        }
    };
    let session = match opened {
        Ok(s) => s,
        Err(e) => {
            undo_switch(usb, knob).await;
            return Err(e);
        }
    };
    let _ = cleared.await;
    publish(events, LinkPhase::HostAttached, None, attempt);
    publish(events, LinkPhase::Iap2Negotiating, None, attempt);
    let mut ended = session.ended.clone();
    tokio::select! {
        sent = sessions.send(session) => {
            if sent.is_err() {
                revert_blocking(knob).await;
                return Ok(AttemptEnd::Retry { host_was_up: false, car_saw_failure: true });
            }
        }
        () = shutdown.wait() => {
            revert_blocking(knob).await;
            return Ok(AttemptEnd::Shutdown);
        }
    }
    tracing::info!("usb: host phase up; {}", UsbPhase::Accessory.as_str());
    // Only now, outside the car's start-up window (about 4 s from its
    // enumeration to our iAP2 SYN), and not awaited: the fsyncs must not hold
    // up the session.
    let remember_usb = usb.clone();
    tokio::task::spawn_blocking(move || {
        remember_car(&remember_usb, car_vid, car_pid);
    });

    let end = loop {
        if let Some(end) = *ended.borrow_and_update() {
            break end;
        }
        tokio::select! {
            changed = ended.changed() => {
                if changed.is_err() {
                    break HostEnd::TransferError;
                }
            }
            () = shutdown.wait() => break HostEnd::Shutdown,
        }
    };
    tracing::info!("usb: host phase ended: {end:?}");
    revert_blocking(knob).await;
    if end == HostEnd::Shutdown {
        return Ok(AttemptEnd::Shutdown);
    }
    Ok(AttemptEnd::Retry {
        host_was_up: true,
        car_saw_failure: false,
    })
}
