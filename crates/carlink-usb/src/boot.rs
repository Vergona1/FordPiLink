//! Boot-loop guard and status vocabulary (spec 01 sections 5.5 and 6, spec 05
//! section 1).
//!
//! The switch marker file is written before the controller flips to host and
//! removed once the host phase is up. If the marker is still there at the next
//! start, the last boot ended inside the role switch: the car cut VBUS at the
//! flip. The marker holds the number of consecutive such boots. Pure logic
//! here; the file I/O is in `UsbLink`.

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
    /// `count` reached `brownout_loop_limit`: stop presenting the gadget and
    /// report hold-up hardware or a separate 5 V feed.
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

/// The text written into the switch marker before a flip.
pub fn marker_content(count: u32) -> String {
    format!("{count}\n")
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

#[cfg(test)]
mod tests {
    use super::*;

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
    fn three_brownouts_in_a_row_walk_retry_retry_loop() {
        // The driver writes marker_content(startup_count) before each flip, where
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
