//! Boot-loop guard and status vocabulary (spec 01 sections 5.5 and 6, spec 05
//! section 1).
//!
//! The switch marker file is written before the ACK of `40 51` goes out (the car
//! may cut VBUS as soon as it sees the ACK) and removed once the host phase is
//! up. If the marker is still there at the next start, the last boot ended
//! inside the role switch: the car cut VBUS at the flip. The marker holds the
//! number of consecutive such boots. When the marker is written and removed is
//! decided in `UsbLink`.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use carlink_core::error::CoreError;
use carlink_core::shutdown::Shutdown;

/// How often [`wait_ready`] looks.
const READY_POLL: Duration = Duration::from_millis(50);

/// What the marker found at start-up says about the previous boot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartupCheck {
    /// No marker: the previous run did not die mid-switch.
    Clean,
    /// The previous run died mid-switch; this is the `count`-th time in a row.
    /// Keep going and write `count` into the marker before the next flip.
    Retry {
        /// Consecutive brown-outs including this one.
        count: u32,
    },
    /// `count` reached `brownout_loop_limit`: report hold-up hardware or a
    /// separate 5 V feed and pause before each further try.
    LoopDetected {
        /// Consecutive brown-outs including this one.
        count: u32,
    },
}

/// Parses the marker content. An empty or garbage marker counts as one event.
pub fn parse_marker(content: Option<&str>) -> Option<u32> {
    let text = content?;
    Some(text.trim().parse::<u32>().unwrap_or(0))
}

/// Decides what a start-up with the given marker content means.
pub fn startup_check(marker: Option<&str>, limit: u32) -> StartupCheck {
    let Some(previous) = parse_marker(marker) else {
        return StartupCheck::Clean;
    };
    let count = previous.saturating_add(1);
    if count >= limit.max(1) {
        StartupCheck::LoopDetected { count }
    } else {
        StartupCheck::Retry { count }
    }
}

/// Whether the car watched an attempt fail, which is the only reason to
/// rotate the serial (spec 01 section 1.2: one stable phone otherwise). True
/// when the session did not reach the hand-off although the car had ACKed the
/// role switch or the gadget had to be re-presented at least once. A purely
/// local failure (gadget build, missing role knob, device-phase I/O error
/// with no re-presentation) is not something the car rejected.
pub fn car_saw_failure(role_switch_acked: bool, represents: u32, host_was_up: bool) -> bool {
    !host_was_up && (role_switch_acked || represents > 0)
}

/// The text written into the switch marker before the ACK of `40 51`.
pub fn marker_content(count: u32) -> String {
    format!("{count}\n")
}

/// Writes the switch marker durably (temporary file, fsync, rename, directory
/// fsync). Returns how long that took: the car waits for its ACK meanwhile.
pub fn arm_marker(path: &Path, count: u32) -> Result<Duration, CoreError> {
    let started = Instant::now();
    carlink_core::fsutil::write_atomic(path, marker_content(count).as_bytes())?;
    Ok(started.elapsed())
}

/// Makes the removal of `path` durable (directory fsync). Without it the file
/// can come back when the power goes before the file system commits.
pub fn sync_removal(path: &Path) {
    #[cfg(unix)]
    if let Some(dir) = path.parent()
        && let Err(e) = std::fs::File::open(dir).and_then(|d| d.sync_all())
    {
        tracing::warn!("usb: could not sync {}: {e}", dir.display());
    }
    // A directory cannot be fsynced on the other hosts.
    #[cfg(not(unix))]
    let _ = path;
}

/// The switch marker of one device phase.
#[derive(Debug)]
pub struct SwitchMarker {
    path: PathBuf,
    count: u32,
    /// A write was attempted: a file of this device phase may exist.
    touched: AtomicBool,
    /// The marker is durable.
    written: AtomicBool,
}

impl SwitchMarker {
    /// A marker that will hold `count` at `path`. Writes nothing yet.
    pub fn new(path: PathBuf, count: u32) -> Self {
        Self {
            path,
            count,
            touched: AtomicBool::new(false),
            written: AtomicBool::new(false),
        }
    }

    /// Where the marker is.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Makes the marker durable and returns how long that took, or `None` when
    /// it already was. The second case matters: a car that gave up waiting for
    /// its ACK asks again, and that request must be answered at once.
    pub fn arm(&self) -> Result<Option<Duration>, CoreError> {
        if self.written.load(Ordering::Relaxed) {
            return Ok(None);
        }
        self.touched.store(true, Ordering::Relaxed);
        let took = arm_marker(&self.path, self.count)?;
        self.written.store(true, Ordering::Relaxed);
        Ok(Some(took))
    }

    /// Removes the marker if this device phase wrote it. A marker of an earlier
    /// start is left alone.
    pub fn disarm(&self) -> std::io::Result<()> {
        if !self.touched.load(Ordering::Relaxed) {
            return Ok(());
        }
        self.written.store(false, Ordering::Relaxed);
        match std::fs::remove_file(&self.path) {
            Ok(()) => sync_removal(&self.path),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        self.touched.store(false, Ordering::Relaxed);
        Ok(())
    }
}

/// Status strings published for the UI and the status endpoint, mirroring the
/// sysfs strings of spec 01 section 6.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum UsbPhase {
    /// Nothing done yet.
    Initial,
    /// Gadget bound to the UDC.
    Bind,
    /// Configuration selected by the car.
    Enabled,
    /// Gadget unbound or disabled.
    Disabled,
    /// Bus suspended (device phase only: logged).
    Suspended,
    /// Role switch in progress.
    RoleSwitch,
    /// Role switch failed; rebuilding.
    RoleSwitchFailed,
    /// We are host and the car's device is claimed.
    Accessory,
    /// Unbound during teardown.
    Unbind,
}

impl UsbPhase {
    /// The status string.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Initial => "initial",
            Self::Bind => "bind",
            Self::Enabled => "enabled",
            Self::Disabled => "disabled",
            Self::Suspended => "suspended",
            Self::RoleSwitch => "roleswitch",
            Self::RoleSwitchFailed => "roleswitchfailed",
            Self::Accessory => "accessory",
            Self::Unbind => "unbind",
        }
    }
}

/// Delay before re-presenting the gadget after `configured` without `40 51`:
/// `min(grace * 2^attempt, 60 s)` (spec 01 section 2.4).
pub fn represent_delay_ms(grace_ms: u64, attempt: u32) -> u64 {
    let factor = 1u64.checked_shl(attempt.min(20)).unwrap_or(u64::MAX);
    grace_ms.saturating_mul(factor).min(60_000)
}

/// Waits until `ready` holds, at most `budget`. `false` when shutdown fired.
///
/// The daemon starts as early in the boot as it can, possibly before the kernel
/// has set up the USB controller. Without this wait that would count as a failed
/// attempt, and the phone would appear a whole attempt spacing (20 s) later.
pub async fn wait_ready(
    ready: impl Fn() -> bool,
    budget: Duration,
    shutdown: &mut Shutdown,
) -> bool {
    let started = Instant::now();
    while !ready() {
        if started.elapsed() >= budget {
            tracing::warn!("usb: no USB device controller after {budget:?}");
            break;
        }
        tokio::select! {
            () = tokio::time::sleep(READY_POLL) => {}
            () = shutdown.wait() => return false,
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn an_early_start_waits_for_the_controller_but_not_for_ever() {
        let (stop, mut shutdown) = carlink_core::shutdown::ShutdownHandle::new();
        let looks = std::cell::Cell::new(0);
        let third = || {
            looks.set(looks.get() + 1);
            looks.get() >= 3
        };
        assert!(wait_ready(third, Duration::from_secs(10), &mut shutdown).await);
        assert_eq!(looks.get(), 3);
        // Nothing there: the attempts start all the same and report it.
        assert!(wait_ready(|| false, Duration::ZERO, &mut shutdown).await);
        stop.trigger();
        assert!(!wait_ready(|| false, Duration::from_secs(10), &mut shutdown).await);
    }

    #[test]
    fn local_failures_do_not_count_as_seen_by_the_car() {
        // Gadget build error, device-phase I/O error: no ACK, no re-present.
        assert!(!car_saw_failure(false, 0, false));
    }

    #[test]
    fn a_failure_after_the_ack_or_a_represent_was_seen_by_the_car() {
        assert!(car_saw_failure(true, 0, false));
        assert!(car_saw_failure(false, 1, false));
        assert!(car_saw_failure(true, 3, false));
    }

    #[test]
    fn a_session_that_reached_the_hand_off_is_not_a_failure() {
        assert!(!car_saw_failure(true, 0, true));
        assert!(!car_saw_failure(true, 2, true));
    }

    #[test]
    fn no_marker_is_clean() {
        assert_eq!(startup_check(None, 3), StartupCheck::Clean);
    }

    #[test]
    fn marker_counts_consecutive_brownouts_up_to_the_limit() {
        assert_eq!(
            startup_check(Some("0"), 3),
            StartupCheck::Retry { count: 1 }
        );
        assert_eq!(
            startup_check(Some("1\n"), 3),
            StartupCheck::Retry { count: 2 }
        );
        assert_eq!(
            startup_check(Some("2"), 3),
            StartupCheck::LoopDetected { count: 3 }
        );
        assert_eq!(
            startup_check(Some("9"), 3),
            StartupCheck::LoopDetected { count: 10 }
        );
    }

    #[test]
    fn garbage_marker_counts_as_one_event() {
        assert_eq!(
            startup_check(Some("junk"), 3),
            StartupCheck::Retry { count: 1 }
        );
        assert_eq!(
            startup_check(Some(""), 1),
            StartupCheck::LoopDetected { count: 1 }
        );
    }

    #[test]
    fn marker_round_trip() {
        assert_eq!(parse_marker(Some(&marker_content(4))), Some(4));
    }

    #[test]
    fn a_repeated_request_does_not_write_the_marker_again() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("marker");
        let marker = SwitchMarker::new(path.clone(), 1);
        assert!(marker.arm().unwrap().is_some());
        assert!(marker.arm().unwrap().is_none(), "already durable");
        marker.disarm().unwrap();
        assert!(!path.exists());
        // After the removal the next request writes it again.
        assert!(marker.arm().unwrap().is_some());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "1\n");
    }

    #[test]
    fn a_failed_marker_write_is_tried_again() {
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().join("state");
        std::fs::write(&parent, "a file, not a directory").unwrap();
        let marker = SwitchMarker::new(parent.join("marker"), 0);
        assert!(marker.arm().is_err());
        std::fs::remove_file(&parent).unwrap();
        assert!(marker.arm().unwrap().is_some());
    }

    #[test]
    fn disarm_keeps_the_marker_of_an_earlier_start() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("marker");
        std::fs::write(&path, "1\n").unwrap();
        SwitchMarker::new(path.clone(), 2).disarm().unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "1\n");
    }

    #[test]
    fn three_brownouts_in_a_row_walk_retry_retry_loop() {
        // The driver writes marker_content(startup_count) before each ACK, where
        // startup_count is 0 after a clean start and the Retry count otherwise.
        // Boot 1 flips and dies; boots 2 to 4 each die inside the flip too.
        let limit = 3;
        let mut marker: Option<String> = None;
        let mut seen = Vec::new();
        for _boot in 0..4 {
            let check = startup_check(marker.as_deref(), limit);
            let startup_count = match check {
                StartupCheck::Clean => 0,
                StartupCheck::Retry { count } => count,
                StartupCheck::LoopDetected { count } => {
                    seen.push(check);
                    assert_eq!(count, 3);
                    break;
                }
            };
            seen.push(check);
            marker = Some(marker_content(startup_count));
        }
        assert_eq!(
            seen,
            vec![
                StartupCheck::Clean,
                StartupCheck::Retry { count: 1 },
                StartupCheck::Retry { count: 2 },
                StartupCheck::LoopDetected { count: 3 },
            ]
        );
    }

    #[test]
    fn phase_strings_match_spec() {
        assert_eq!(UsbPhase::RoleSwitchFailed.as_str(), "roleswitchfailed");
        assert_eq!(UsbPhase::Accessory.as_str(), "accessory");
    }

    #[test]
    fn represent_delay_doubles_and_caps() {
        assert_eq!(represent_delay_ms(45_000, 0), 45_000);
        assert_eq!(represent_delay_ms(45_000, 1), 60_000);
        assert_eq!(represent_delay_ms(500, 3), 4_000);
        assert_eq!(represent_delay_ms(500, 200), 60_000);
    }
}
