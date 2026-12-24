//! Control-request handling of the device phase, as pure functions (spec 01
//! sections 2.1 and 3.5).
//!
//! `classify` is the table of spec 01 section 2.1. It does no I/O: the poll
//! loop in `ffs` performs the one read or write the answer asks for.

use carlink_core::config::UnknownRequestPolicy;

use crate::descriptors;

/// `FUNCTIONFS_BIND` ... event types of `struct usb_functionfs_event`.
pub const EV_BIND: u8 = 0;
/// `FUNCTIONFS_UNBIND`.
pub const EV_UNBIND: u8 = 1;
/// `FUNCTIONFS_ENABLE`.
pub const EV_ENABLE: u8 = 2;
/// `FUNCTIONFS_DISABLE`.
pub const EV_DISABLE: u8 = 3;
/// `FUNCTIONFS_SETUP`.
pub const EV_SETUP: u8 = 4;
/// `FUNCTIONFS_SUSPEND`.
pub const EV_SUSPEND: u8 = 5;
/// `FUNCTIONFS_RESUME`.
pub const EV_RESUME: u8 = 6;

/// Size of `struct usb_functionfs_event` (8 bytes of setup, type, 3 pad).
pub const EVENT_SIZE: usize = 12;

/// A decoded control request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Setup {
    /// `bmRequestType`.
    pub request_type: u8,
    /// `bRequest`.
    pub request: u8,
    /// `wValue`.
    pub value: u16,
    /// `wIndex` (interface-recipient requests carry the FunctionFS-local index).
    pub index: u16,
    /// `wLength`.
    pub length: u16,
}

impl Setup {
    /// Decodes the 8-byte setup packet.
    pub fn from_bytes(b: &[u8; 8]) -> Self {
        Self {
            request_type: b[0],
            request: b[1],
            value: u16::from_le_bytes([b[2], b[3]]),
            index: u16::from_le_bytes([b[4], b[5]]),
            length: u16::from_le_bytes([b[6], b[7]]),
        }
    }

    /// `true` for device-to-host requests.
    pub fn is_in(&self) -> bool {
        self.request_type & 0x80 != 0
    }

    /// Vendor (`0x40`) type, class (`0x20`) or standard (`0x00`).
    pub fn kind_bits(&self) -> u8 {
        self.request_type & 0x60
    }

    /// Recipient bits (`0` device, `1` interface, `2` endpoint).
    pub fn recipient(&self) -> u8 {
        self.request_type & 0x1F
    }
}

/// One event read from an `ep0` descriptor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event {
    /// A control request to answer.
    Setup(Setup),
    /// Any other event type.
    Other(u8),
}

/// Decodes a 12-byte event. Returns `None` for a short read (ignored by spec).
pub fn parse_event(buf: &[u8]) -> Option<Event> {
    if buf.len() < EVENT_SIZE {
        return None;
    }
    let mut setup = [0u8; 8];
    setup.copy_from_slice(&buf[..8]);
    match buf[8] {
        EV_SETUP => Some(Event::Setup(Setup::from_bytes(&setup))),
        other => Some(Event::Other(other)),
    }
}

/// What the answer to a request is, in terms of the one syscall the poll loop
/// performs on `ep0`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Answer {
    /// IN request: `write` these bytes (already truncated to `wLength`). An
    /// empty vector is a real zero-length write.
    Data(Vec<u8>),
    /// Zero-length acknowledgement. For OUT requests the loop performs a
    /// `read` of `wLength` bytes, which is the status stage; for IN requests
    /// with nothing to send it is a zero-length write.
    Ack,
    /// Wrong direction on purpose: the kernel halts ep0 (`EL2HLT`).
    Stall,
}

/// The decision for one request, with the metadata the log and the role
/// switch need.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Decision {
    /// What to do on the wire.
    pub answer: Answer,
    /// `true` when this request is the role-switch request (`40 51` with a
    /// switching wValue, see [`AnswerPolicy::role_switch_on_any_value`]).
    pub role_switch: bool,
    /// `true` when the car sent `40 51` and asked us to stay a device (the
    /// request was ACKed and no switch follows). The device phase must not
    /// re-present while this is in effect.
    pub stay_device: bool,
    /// Short label for the log, e.g. `hid_report_descriptor`.
    pub label: &'static str,
}

/// Settings `classify` needs from the configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnswerPolicy<'a> {
    /// Answer `C0 53` with zeros.
    pub hide_carplay: bool,
    /// Reply bytes for `C0 45`.
    pub usbmux_mode_reply: &'a [u8],
    /// What to do with unknown vendor OUT requests.
    pub unknown_vendor_out: UnknownRequestPolicy,
    /// Also switch roles on `40 51` with wValue 0 (catplay behaviour, which
    /// ignores wValue): every value then switches. Off: only wValue 1 switches.
    pub role_switch_on_any_value: bool,
    /// The HID report descriptor (served for `81 06 2200`).
    pub hid_report: &'a [u8],
}

/// Reply bytes truncated to the requested length.
fn truncated(mut bytes: Vec<u8>, wlength: u16) -> Vec<u8> {
    bytes.truncate(wlength as usize);
    bytes
}

/// Answers one control request (spec 01 section 2.1).
pub fn classify(setup: &Setup, policy: &AnswerPolicy<'_>) -> Decision {
    let s = *setup;
    let d = |answer: Answer, label: &'static str| Decision {
        answer,
        role_switch: false,
        stay_device: false,
        label,
    };
    match (s.request_type, s.request) {
        // HID SET_IDLE.
        (0x21, 0x0A) => d(Answer::Ack, "hid_set_idle"),
        // GET_DESCRIPTOR(HID report).
        (0x81, 0x06) if s.value == 0x2200 => d(
            Answer::Data(truncated(policy.hid_report.to_vec(), s.length)),
            "hid_report_descriptor",
        ),
        // GET_DESCRIPTOR(HID): a head unit may read it before the report
        // descriptor (UNCONFIRMED for SYNC 4).
        (0x81, 0x06) if s.value == 0x2100 => d(
            Answer::Data(truncated(descriptors::hid_class_desc().to_vec(), s.length)),
            "hid_descriptor",
        ),
        // Apple capabilities: "can you do CarPlay?" -> 01 00 00 00.
        (0xC0, 0x53) => {
            let reply = if policy.hide_carplay {
                vec![0, 0, 0, 0]
            } else {
                vec![1, 0, 0, 0]
            };
            d(
                Answer::Data(truncated(reply, s.length)),
                "carplay_capabilities",
            )
        }
        // Accessory power capability offered by the car.
        (0x40, 0x40) => d(Answer::Ack, "power_offer"),
        // Role switch to host: wValue 1 (or any value when configured).
        (0x40, 0x51) => {
            let switch = s.value == 1 || policy.role_switch_on_any_value;
            if switch {
                Decision {
                    answer: Answer::Ack,
                    role_switch: true,
                    stay_device: false,
                    label: "role_switch_request",
                }
            } else {
                Decision {
                    answer: Answer::Ack,
                    role_switch: false,
                    stay_device: true,
                    label: "stay_device",
                }
            }
        }
        // HID GET_REPORT: zeros.
        (0xA1, 0x01) => d(Answer::Data(vec![0; s.length as usize]), "hid_get_report"),
        // HID SET_REPORT: the data stage is read and ignored.
        (0x21, 0x09) => d(Answer::Ack, "hid_set_report"),
        // usbmux GET_MODE.
        (0xC0, 0x45) => d(
            Answer::Data(truncated(policy.usbmux_mode_reply.to_vec(), s.length)),
            "usbmux_get_mode",
        ),
        // usbmux SET_MODE used by non-certified receivers, and AOA probe.
        (0xC0, 0x52) | (0xC0, 0x33) | (0x40, 0x33) => d(Answer::Stall, "usbmux_or_aoa_probe"),
        _ => classify_fallback(&s, policy),
    }
}

/// Carries out one decided request in the order that survives a power cut:
/// `log`, then, for a role-switch request only, `before_switch_ack`, then
/// `answer` (the syscall that puts the status stage on the wire). The car may
/// cut VBUS as soon as it sees the ACK, so whatever must be on disk by then
/// belongs in the first two. Returns what `answer` returned.
pub fn carry_out<R>(
    decision: &Decision,
    log: impl FnOnce(),
    before_switch_ack: Option<&(dyn Fn() + Send + Sync)>,
    answer: impl FnOnce() -> R,
) -> R {
    log();
    if decision.role_switch
        && let Some(hook) = before_switch_ack
    {
        hook();
    }
    answer()
}

fn classify_fallback(s: &Setup, policy: &AnswerPolicy<'_>) -> Decision {
    let answer = if s.is_in() {
        Answer::Stall
    } else if s.kind_bits() == 0x40 {
        match policy.unknown_vendor_out {
            UnknownRequestPolicy::Stall => Answer::Stall,
            UnknownRequestPolicy::Ack => Answer::Ack,
        }
    } else {
        // Class and standard OUT requests are acknowledged.
        Answer::Ack
    };
    Decision {
        answer,
        role_switch: false,
        stay_device: false,
        label: if s.is_in() {
            "unknown_in"
        } else {
            "unknown_out"
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HID: &[u8] = &[0xAA; 208];
    const MUX: &[u8] = &[0x03, 0x03, 0x03, 0x00];

    fn policy() -> AnswerPolicy<'static> {
        AnswerPolicy {
            hide_carplay: false,
            usbmux_mode_reply: MUX,
            unknown_vendor_out: UnknownRequestPolicy::Stall,
            role_switch_on_any_value: false,
            hid_report: HID,
        }
    }

    fn req(t: u8, r: u8, v: u16, i: u16, l: u16) -> Setup {
        Setup {
            request_type: t,
            request: r,
            value: v,
            index: i,
            length: l,
        }
    }

    fn check(setup: Setup, p: &AnswerPolicy<'_>, want: Answer, label: &str) {
        let got = classify(&setup, p);
        assert_eq!(got.answer, want, "answer for {setup:?}");
        assert_eq!(got.label, label, "label for {setup:?}");
    }

    #[test]
    fn set_idle_is_acked() {
        check(
            req(0x21, 0x0A, 0, 2, 0),
            &policy(),
            Answer::Ack,
            "hid_set_idle",
        );
    }

    #[test]
    fn hid_report_is_served_truncated_to_wlength() {
        let p = policy();
        check(
            req(0x81, 0x06, 0x2200, 0, 96),
            &p,
            Answer::Data(vec![0xAA; 96]),
            "hid_report_descriptor",
        );
        let full = classify(&req(0x81, 0x06, 0x2200, 0, 512), &p);
        assert_eq!(full.answer, Answer::Data(vec![0xAA; 208]));
    }

    #[test]
    fn hid_descriptor_is_served_truncated_to_wlength() {
        let p = policy();
        check(
            req(0x81, 0x06, 0x2100, 0, 9),
            &p,
            Answer::Data(vec![0x09, 0x21, 0x11, 0x01, 0x00, 0x01, 0x22, 0xD0, 0x00]),
            "hid_descriptor",
        );
        check(
            req(0x81, 0x06, 0x2100, 0, 4),
            &p,
            Answer::Data(vec![0x09, 0x21, 0x11, 0x01]),
            "hid_descriptor",
        );
    }

    #[test]
    fn the_marker_is_on_disk_before_the_role_switch_is_acked() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("state").join("role_switch.marker");
        let hook_path = marker.clone();
        let hook = move || {
            crate::boot::arm_marker(&hook_path, 2).unwrap();
        };
        let switch = classify(&req(0x40, 0x51, 1, 0, 0), &policy());
        let mut on_disk_at_ack = None;
        carry_out(
            &switch,
            || {},
            Some(&hook),
            || on_disk_at_ack = std::fs::read_to_string(&marker).ok(),
        );
        assert_eq!(on_disk_at_ack.as_deref(), Some("2\n"));
    }

    #[test]
    fn only_a_role_switch_runs_the_hook_and_a_missing_hook_still_acks() {
        let armed = std::sync::atomic::AtomicBool::new(false);
        let hook = || armed.store(true, std::sync::atomic::Ordering::Relaxed);
        for other in [
            req(0x40, 0x51, 0, 0, 0),
            req(0x40, 0x40, 0, 0, 0),
            req(0xC0, 0x53, 0, 0, 4),
        ] {
            let mut answered = false;
            let d = classify(&other, &policy());
            carry_out(&d, || {}, Some(&hook), || answered = true);
            assert!(answered);
        }
        assert!(!armed.load(std::sync::atomic::Ordering::Relaxed));
        let mut answered = false;
        let switch = classify(&req(0x40, 0x51, 1, 0, 0), &policy());
        carry_out(&switch, || {}, None, || answered = true);
        assert!(answered);
    }

    #[test]
    fn hid_report_needs_the_report_value() {
        // A different descriptor type is not the HID report.
        let d = classify(&req(0x81, 0x06, 0x0100, 0, 18), &policy());
        assert_eq!(d.label, "unknown_in");
        assert_eq!(d.answer, Answer::Stall);
    }

    #[test]
    fn capabilities_answer_01_truncated() {
        let p = policy();
        check(
            req(0xC0, 0x53, 0, 0, 4),
            &p,
            Answer::Data(vec![1, 0, 0, 0]),
            "carplay_capabilities",
        );
        check(
            req(0xC0, 0x53, 0, 0, 1),
            &p,
            Answer::Data(vec![1]),
            "carplay_capabilities",
        );
    }

    #[test]
    fn hide_carplay_answers_zeros() {
        let mut p = policy();
        p.hide_carplay = true;
        check(
            req(0xC0, 0x53, 0, 0, 4),
            &p,
            Answer::Data(vec![0, 0, 0, 0]),
            "carplay_capabilities",
        );
    }

    #[test]
    fn power_offer_is_acked() {
        check(
            req(0x40, 0x40, 500, 1000, 0),
            &policy(),
            Answer::Ack,
            "power_offer",
        );
    }

    #[test]
    fn role_switch_only_on_wvalue_one() {
        let p = policy();
        let yes = classify(&req(0x40, 0x51, 1, 0, 0), &p);
        assert!(yes.role_switch);
        assert_eq!(yes.answer, Answer::Ack);
        let no = classify(&req(0x40, 0x51, 0, 0, 0), &p);
        assert!(!no.role_switch);
        assert_eq!(no.label, "stay_device");
        let other = classify(&req(0x40, 0x51, 7, 0, 0), &p);
        assert!(!other.role_switch);
    }

    #[test]
    fn role_switch_on_any_value_when_configured() {
        // catplay ignores wValue: every value, including 0, switches.
        let mut p = policy();
        p.role_switch_on_any_value = true;
        for value in [0u16, 2, 7] {
            let d = classify(&req(0x40, 0x51, value, 0, 0), &p);
            assert!(d.role_switch, "wValue {value} must switch");
            assert!(!d.stay_device, "wValue {value} must not stay");
            assert_eq!(d.answer, Answer::Ack);
        }
    }

    #[test]
    fn stay_device_is_set_only_for_a_non_switching_role_request() {
        let p = policy();
        let stay = classify(&req(0x40, 0x51, 0, 0, 0), &p);
        assert!(stay.stay_device);
        assert!(!stay.role_switch);
        assert_eq!(stay.answer, Answer::Ack);
        assert!(!classify(&req(0x40, 0x51, 1, 0, 0), &p).stay_device);
        assert!(!classify(&req(0x40, 0x40, 0, 0, 0), &p).stay_device);
    }

    #[test]
    fn role_switch_requires_vendor_out() {
        // Same bRequest in the IN direction is not the role switch.
        let d = classify(&req(0xC0, 0x51, 1, 0, 0), &policy());
        assert!(!d.role_switch);
    }

    #[test]
    fn hid_get_report_returns_zeros() {
        check(
            req(0xA1, 0x01, 0x0100, 2, 4),
            &policy(),
            Answer::Data(vec![0; 4]),
            "hid_get_report",
        );
    }

    #[test]
    fn hid_set_report_is_read_and_acked() {
        check(
            req(0x21, 0x09, 0x0200, 2, 8),
            &policy(),
            Answer::Ack,
            "hid_set_report",
        );
    }

    #[test]
    fn usbmux_get_mode_uses_configured_reply() {
        let p = policy();
        check(
            req(0xC0, 0x45, 0, 0, 4),
            &p,
            Answer::Data(vec![3, 3, 3, 0]),
            "usbmux_get_mode",
        );
        check(
            req(0xC0, 0x45, 0, 0, 1),
            &p,
            Answer::Data(vec![3]),
            "usbmux_get_mode",
        );
    }

    #[test]
    fn usbmux_set_mode_and_aoa_probe_are_stalled() {
        let p = policy();
        check(
            req(0xC0, 0x52, 0, 4, 1),
            &p,
            Answer::Stall,
            "usbmux_or_aoa_probe",
        );
        check(
            req(0xC0, 0x33, 0, 0, 2),
            &p,
            Answer::Stall,
            "usbmux_or_aoa_probe",
        );
        check(
            req(0x40, 0x33, 0, 0, 0),
            &p,
            Answer::Stall,
            "usbmux_or_aoa_probe",
        );
    }

    #[test]
    fn unknown_in_is_stalled() {
        let d = classify(&req(0xC0, 0x99, 0, 0, 8), &policy());
        assert_eq!(d.answer, Answer::Stall);
        assert_eq!(d.label, "unknown_in");
    }

    #[test]
    fn unknown_vendor_out_follows_policy() {
        let mut p = policy();
        assert_eq!(
            classify(&req(0x40, 0x77, 0, 0, 0), &p).answer,
            Answer::Stall
        );
        p.unknown_vendor_out = UnknownRequestPolicy::Ack;
        assert_eq!(classify(&req(0x40, 0x77, 0, 0, 0), &p).answer, Answer::Ack);
    }

    #[test]
    fn class_and_standard_out_are_acked_regardless_of_policy() {
        let mut p = policy();
        p.unknown_vendor_out = UnknownRequestPolicy::Stall;
        assert_eq!(classify(&req(0x20, 0x77, 0, 0, 0), &p).answer, Answer::Ack);
        assert_eq!(classify(&req(0x00, 0x09, 1, 0, 0), &p).answer, Answer::Ack);
    }

    #[test]
    fn parse_event_decodes_setup_and_others() {
        let mut buf = [0u8; 12];
        buf[0] = 0x40;
        buf[1] = 0x51;
        buf[2] = 1;
        buf[8] = EV_SETUP;
        match parse_event(&buf) {
            Some(Event::Setup(s)) => {
                assert_eq!(s.request, 0x51);
                assert_eq!(s.value, 1);
                assert!(!s.is_in());
                assert_eq!(s.recipient(), 0);
            }
            other => panic!("unexpected {other:?}"),
        }
        buf[8] = EV_SUSPEND;
        assert_eq!(parse_event(&buf), Some(Event::Other(EV_SUSPEND)));
        assert_eq!(parse_event(&buf[..5]), None);
    }
}
