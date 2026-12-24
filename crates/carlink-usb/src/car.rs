//! Recognising the car's device in host phase, from raw descriptor bytes
//! (spec 01 section 5), and the usbcore quirk string for it (section 4.4).
//!
//! Everything here is pure. The Linux host code reads the sysfs `descriptors`
//! file (binary, no string requests) and passes the bytes in. The car is
//! identified by interface class codes, never by its strings.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

/// Descriptor type: configuration.
const DT_CONFIG: u8 = 0x02;
/// Descriptor type: interface.
const DT_INTERFACE: u8 = 0x04;
/// Descriptor type: endpoint.
const DT_ENDPOINT: u8 = 0x05;

/// Quirk flag `a`: `USB_QUIRK_STRING_FETCH_255` (spec 01 section 4.4).
pub const QUIRK_STRING_FETCH_255: char = 'a';
/// Quirk flag `k`: `USB_QUIRK_NO_LPM`.
pub const QUIRK_NO_LPM: char = 'k';

/// The Jaguar's VID:PID, the seed of the known-car list.
pub const SEED_CAR: (u16, u16) = (0x8086, 0x9999);

/// One endpoint of an interface.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Endpoint {
    /// `bEndpointAddress`.
    pub address: u8,
    /// `bmAttributes`.
    pub attributes: u8,
    /// `wMaxPacketSize`.
    pub max_packet: u16,
    /// `bInterval`.
    pub interval: u8,
}

impl Endpoint {
    /// `true` for IN endpoints.
    pub fn is_in(&self) -> bool {
        self.address & 0x80 != 0
    }

    /// `true` for bulk endpoints.
    pub fn is_bulk(&self) -> bool {
        self.attributes & 0x03 == 0x02
    }

    /// `true` for interrupt endpoints.
    pub fn is_interrupt(&self) -> bool {
        self.attributes & 0x03 == 0x03
    }
}

/// One interface (one alternate setting) of the car's configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Interface {
    /// `bInterfaceNumber`.
    pub number: u8,
    /// `bAlternateSetting`.
    pub alt: u8,
    /// `bInterfaceClass`, `bInterfaceSubClass`, `bInterfaceProtocol`.
    pub class: (u8, u8, u8),
    /// Endpoints of this alternate setting.
    pub endpoints: Vec<Endpoint>,
}

/// The active configuration from the text of sysfs `bConfigurationValue`. The
/// file is empty, and this returns `None`, until the kernel has configured the
/// device; before that it has no interface nodes and cannot be claimed.
pub fn parse_configuration_value(text: &str) -> Option<u8> {
    text.trim().parse::<u8>().ok().filter(|&v| v > 0)
}

/// The sysfs directory of one interface of a device: `1-1.2` in configuration
/// 1 gives `1-1.2:1.<interface>`.
pub fn interface_dir(device_sysfs: &Path, config_value: u8, interface: u8) -> PathBuf {
    let name = device_sysfs
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    device_sysfs.with_file_name(format!("{name}:{config_value}.{interface}"))
}

/// Parses the interface and endpoint descriptors of the first configuration
/// in a raw `descriptors` blob. Malformed lengths stop the parse; what was
/// read so far is returned. Never panics on car input.
pub fn parse_interfaces(blob: &[u8]) -> Vec<Interface> {
    parse_configuration(blob, None)
}

/// Like [`parse_interfaces`], for the configuration whose
/// `bConfigurationValue` is `config_value` (`None`: the first one).
pub fn parse_configuration(blob: &[u8], config_value: Option<u8>) -> Vec<Interface> {
    let mut out: Vec<Interface> = Vec::new();
    let mut pos = 0usize;
    // Interfaces ahead of any configuration descriptor count as wanted only
    // when no particular configuration was asked for.
    let mut wanted = config_value.is_none();
    let mut seen_wanted = false;
    while pos + 2 <= blob.len() {
        let len = blob[pos] as usize;
        let kind = blob[pos + 1];
        if len < 2 || pos + len > blob.len() {
            break;
        }
        let d = &blob[pos..pos + len];
        match kind {
            DT_CONFIG => {
                if seen_wanted {
                    break; // the wanted configuration ends here
                }
                wanted = config_value.is_none_or(|v| d.get(5) == Some(&v));
                seen_wanted = wanted;
            }
            DT_INTERFACE if len >= 9 && wanted => out.push(Interface {
                number: d[2],
                alt: d[3],
                class: (d[5], d[6], d[7]),
                endpoints: Vec::new(),
            }),
            DT_ENDPOINT if len >= 7 && wanted => {
                if let Some(last) = out.last_mut() {
                    last.endpoints.push(Endpoint {
                        address: d[2],
                        attributes: d[3],
                        max_packet: u16::from_le_bytes([d[4], d[5]]),
                        interval: d[6],
                    });
                }
            }
            _ => {}
        }
        pos += len;
    }
    out
}

/// The iAP2 bulk pair of the car: a vendor interface with bulk IN and OUT.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Iap2Pair {
    /// Interface number.
    pub interface: u8,
    /// Alternate setting that carries the bulk pair (select it if non-zero).
    pub alt: u8,
    /// Bulk IN address.
    pub bulk_in: u8,
    /// Bulk OUT address.
    pub bulk_out: u8,
    /// Optional interrupt IN on the same alternate setting (polled, discarded).
    pub interrupt_in: Option<u8>,
}

/// The car's CDC-NCM function.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NcmFunction {
    /// Control interface (`02/0D/00`).
    pub control_interface: u8,
    /// Data interface (`0A/00/01`).
    pub data_interface: u8,
    /// Data alternate setting with the bulk pair.
    pub data_alt: u8,
    /// Data bulk IN.
    pub bulk_in: u8,
    /// Data bulk OUT.
    pub bulk_out: u8,
    /// `wMaxPacketSize` of the data bulk OUT endpoint (short-packet padding).
    pub bulk_out_max_packet: u16,
}

/// What the car looks like, as far as the host phase needs it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CarShape {
    /// The iAP2 pair, when found.
    pub iap2: Option<Iap2Pair>,
    /// The NCM function, when present (it may appear late).
    pub ncm: Option<NcmFunction>,
}

/// `true` when a class triple is the iAP2 interface (`FF/F0/00`).
pub fn is_iap2_class(class: (u8, u8, u8)) -> bool {
    class == (0xFF, 0xF0, 0x00)
}

/// Finds the iAP2 pair and the NCM function in parsed interfaces.
///
/// The iAP2 pair is taken from a vendor (`0xFF`) interface with a bulk IN and
/// a bulk OUT on some alternate setting; `FF/F0/00` is preferred. NCM is the
/// `02/0D` control interface plus a `0A/00` data interface with a bulk pair.
pub fn shape_of(interfaces: &[Interface]) -> CarShape {
    let iap2 = pick_iap2(interfaces);
    let ncm = pick_ncm(interfaces);
    CarShape { iap2, ncm }
}

fn bulk_pair(endpoints: &[Endpoint]) -> Option<(u8, u8)> {
    let bulk_in = endpoints.iter().find(|e| e.is_bulk() && e.is_in())?.address;
    let bulk_out = endpoints
        .iter()
        .find(|e| e.is_bulk() && !e.is_in())?
        .address;
    Some((bulk_in, bulk_out))
}

fn pick_iap2(interfaces: &[Interface]) -> Option<Iap2Pair> {
    let mut best: Option<(u8, Iap2Pair)> = None;
    for iface in interfaces.iter().filter(|i| i.class.0 == 0xFF) {
        let Some((bulk_in, bulk_out)) = bulk_pair(&iface.endpoints) else {
            continue;
        };
        // The class matters most; alt 0 breaks ties. FF/F0/00 alt 1 therefore
        // outranks any other vendor interface on alt 0.
        let class_rank: u8 = if is_iap2_class(iface.class) { 2 } else { 1 };
        let rank = class_rank * 2 + u8::from(iface.alt == 0);
        let candidate = Iap2Pair {
            interface: iface.number,
            alt: iface.alt,
            bulk_in,
            bulk_out,
            interrupt_in: iface
                .endpoints
                .iter()
                .find(|e| e.is_interrupt() && e.is_in())
                .map(|e| e.address),
        };
        if best.as_ref().is_none_or(|(r, _)| rank > *r) {
            best = Some((rank, candidate));
        }
    }
    best.map(|(_, p)| p)
}

fn pick_ncm(interfaces: &[Interface]) -> Option<NcmFunction> {
    let control = interfaces.iter().find(|i| i.class == (0x02, 0x0D, 0x00))?;
    let data_if = interfaces
        .iter()
        .filter(|i| i.class.0 == 0x0A && i.number != control.number)
        .find(|i| bulk_pair(&i.endpoints).is_some())?;
    let (bulk_in, bulk_out) = bulk_pair(&data_if.endpoints)?;
    let bulk_out_max_packet = data_if
        .endpoints
        .iter()
        .find(|e| e.is_bulk() && !e.is_in())?
        .max_packet;
    Some(NcmFunction {
        control_interface: control.number,
        data_interface: data_if.number,
        data_alt: data_if.alt,
        bulk_in,
        bulk_out,
        bulk_out_max_packet,
    })
}

/// One line for an interface, shared by the first-contact log and the probe log.
pub fn describe_interface(i: &Interface) -> String {
    let eps: Vec<String> = i
        .endpoints
        .iter()
        .map(|e| {
            format!(
                "{:#04x}/attr{:#04x}/mps{}/int{}",
                e.address, e.attributes, e.max_packet, e.interval
            )
        })
        .collect();
    format!(
        "if {} alt {} class {:02x}/{:02x}/{:02x} eps [{}]",
        i.number,
        i.alt,
        i.class.0,
        i.class.1,
        i.class.2,
        eps.join(" ")
    )
}

/// Hex dump of at most `limit` bytes, with a note of how much was left out.
pub fn hex_dump(bytes: &[u8], limit: usize) -> String {
    let shown = &bytes[..bytes.len().min(limit)];
    let mut out = String::with_capacity(shown.len() * 2);
    for b in shown {
        let _ = write!(out, "{b:02x}");
    }
    if bytes.len() > limit {
        let _ = write!(out, "...(+{} bytes)", bytes.len() - limit);
    }
    out
}

/// The `usbcore.quirks` string that gives the seed car and every car in `extra`
/// the `ak` flags, merged into `existing`. Foreign entries are kept.
pub fn quirks_for_cars(existing: &str, extra: &[(u16, u16)]) -> String {
    let mut cars: Vec<(u16, u16)> = vec![SEED_CAR];
    for c in extra {
        if !cars.contains(c) {
            cars.push(*c);
        }
    }
    merge_quirks(existing, &cars)
}

/// Parses a known-cars file: one `vvvv:pppp` per line. Garbage lines are
/// ignored, duplicates kept once.
pub fn parse_known_cars(text: &str) -> Vec<(u16, u16)> {
    let mut out: Vec<(u16, u16)> = Vec::new();
    for line in text.lines() {
        let Some((v, p)) = line.trim().split_once(':') else {
            continue;
        };
        let (Ok(vid), Ok(pid)) = (u16::from_str_radix(v, 16), u16::from_str_radix(p, 16)) else {
            continue;
        };
        if !out.contains(&(vid, pid)) {
            out.push((vid, pid));
        }
    }
    out
}

/// The known-cars file text for `cars`, one `vvvv:pppp` per line.
pub fn serialize_known_cars(cars: &[(u16, u16)]) -> String {
    let mut out = String::new();
    for (vid, pid) in cars {
        let _ = writeln!(out, "{vid:04x}:{pid:04x}");
    }
    out
}

/// Merges the quirk flags `ak` for every known car into an existing
/// `usbcore.quirks` string (`vid:pid:flags,vid:pid:flags`). Other entries are
/// kept; an existing entry for the same device gains the missing flags.
pub fn merge_quirks(existing: &str, cars: &[(u16, u16)]) -> String {
    let mut entries: Vec<(u16, u16, String)> =
        existing.split(',').filter_map(parse_quirk_entry).collect();
    for &(vid, pid) in cars {
        match entries.iter_mut().find(|(v, p, _)| *v == vid && *p == pid) {
            Some((_, _, flags)) => {
                for f in [QUIRK_STRING_FETCH_255, QUIRK_NO_LPM] {
                    if !flags.contains(f) {
                        flags.push(f);
                    }
                }
            }
            None => entries.push((vid, pid, format!("{QUIRK_STRING_FETCH_255}{QUIRK_NO_LPM}"))),
        }
    }
    let mut out = String::new();
    for (i, (vid, pid, flags)) in entries.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        let _ = write!(out, "{vid:04x}:{pid:04x}:{flags}");
    }
    out
}

fn parse_quirk_entry(entry: &str) -> Option<(u16, u16, String)> {
    let mut parts = entry.trim().splitn(3, ':');
    let vid = u16::from_str_radix(parts.next()?, 16).ok()?;
    let pid = u16::from_str_radix(parts.next()?, 16).ok()?;
    let flags = parts.next().unwrap_or("").to_owned();
    Some((vid, pid, flags))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unconfigured_device_has_no_configuration_value() {
        assert_eq!(parse_configuration_value(""), None);
        assert_eq!(parse_configuration_value("0\n"), None);
        assert_eq!(parse_configuration_value("1\n"), Some(1));
        assert_eq!(parse_configuration_value("300"), None);
    }

    #[test]
    fn interface_directories_follow_the_active_configuration() {
        let dev = Path::new("/sys/bus/usb/devices/1-1.2");
        assert_eq!(
            interface_dir(dev, 1, 1),
            PathBuf::from("/sys/bus/usb/devices/1-1.2:1.1")
        );
        assert_eq!(
            interface_dir(dev, 2, 0),
            PathBuf::from("/sys/bus/usb/devices/1-1.2:2.0")
        );
    }

    #[test]
    fn interfaces_come_from_the_active_configuration() {
        let config = |value: u8, class: u8| {
            let mut b = vec![9, DT_CONFIG, 18, 0, 1, value, 0, 0x80, 50];
            b.extend([9, DT_INTERFACE, value, 0, 0, class, 0, 0, 0]);
            b
        };
        let blob = [config(1, 0x03), config(2, 0xFF), config(3, 0x08)].concat();
        let numbers = |v: Option<u8>| -> Vec<u8> {
            parse_configuration(&blob, v)
                .iter()
                .map(|i| i.number)
                .collect()
        };
        assert_eq!(numbers(Some(2)), [2]);
        assert_eq!(numbers(Some(1)), [1]);
        assert_eq!(numbers(None), [1]);
        assert!(numbers(Some(9)).is_empty());
    }

    /// A configuration with the Jaguar-style layout: FF/F0/00 iAP2 plus NCM.
    fn sample_blob() -> Vec<u8> {
        let mut b = vec![9, DT_CONFIG, 0, 0, 3, 1, 0, 0xC0, 250];
        // Interface 0, alt 0: iAP2 vendor, bulk IN 0x81, bulk OUT 0x02, mps 512.
        b.extend_from_slice(&[9, DT_INTERFACE, 0, 0, 2, 0xFF, 0xF0, 0x00, 0]);
        b.extend_from_slice(&[7, DT_ENDPOINT, 0x81, 0x02, 0x00, 0x02, 0]);
        b.extend_from_slice(&[7, DT_ENDPOINT, 0x02, 0x02, 0x00, 0x02, 0]);
        // Interface 1: CDC control with an interrupt IN.
        b.extend_from_slice(&[9, DT_INTERFACE, 1, 0, 1, 0x02, 0x0D, 0x00, 0]);
        b.extend_from_slice(&[7, DT_ENDPOINT, 0x85, 0x03, 0x10, 0x00, 9]);
        // Interface 2: CDC data, alt 0 empty, alt 1 with bulk pair.
        b.extend_from_slice(&[9, DT_INTERFACE, 2, 0, 0, 0x0A, 0x00, 0x01, 0]);
        b.extend_from_slice(&[9, DT_INTERFACE, 2, 1, 2, 0x0A, 0x00, 0x01, 0]);
        b.extend_from_slice(&[7, DT_ENDPOINT, 0x83, 0x02, 0x00, 0x02, 0]);
        b.extend_from_slice(&[7, DT_ENDPOINT, 0x04, 0x02, 0x00, 0x02, 0]);
        b[0] = 9;
        b
    }

    #[test]
    fn parses_interfaces_and_endpoints() {
        let ifaces = parse_interfaces(&sample_blob());
        assert_eq!(ifaces.len(), 4);
        assert_eq!(ifaces[0].class, (0xFF, 0xF0, 0x00));
        assert_eq!(ifaces[0].endpoints.len(), 2);
        assert!(ifaces[0].endpoints[0].is_in());
        assert_eq!(ifaces[0].endpoints[0].max_packet, 512);
        assert!(ifaces[1].endpoints[0].is_interrupt());
    }

    #[test]
    fn finds_iap2_and_ncm() {
        let shape = shape_of(&parse_interfaces(&sample_blob()));
        let iap2 = shape.iap2.unwrap();
        assert_eq!(iap2.interface, 0);
        assert_eq!((iap2.bulk_in, iap2.bulk_out), (0x81, 0x02));
        assert_eq!(iap2.interrupt_in, None);
        let ncm = shape.ncm.unwrap();
        assert_eq!((ncm.control_interface, ncm.data_interface), (1, 2));
        assert_eq!(ncm.data_alt, 1);
        assert_eq!((ncm.bulk_in, ncm.bulk_out), (0x83, 0x04));
        assert_eq!(ncm.bulk_out_max_packet, 512);
    }

    #[test]
    fn iap2_pair_on_alt_one_is_found_with_its_alt() {
        // Vendor interface with an empty alt 0 and a bulk pair on alt 1.
        let mut b = vec![9, DT_CONFIG, 0, 0, 1, 1, 0, 0xC0, 250];
        b.extend_from_slice(&[9, DT_INTERFACE, 0, 0, 0, 0xFF, 0xF0, 0x00, 0]);
        b.extend_from_slice(&[9, DT_INTERFACE, 0, 1, 2, 0xFF, 0xF0, 0x00, 0]);
        b.extend_from_slice(&[7, DT_ENDPOINT, 0x81, 0x02, 0x00, 0x02, 0]);
        b.extend_from_slice(&[7, DT_ENDPOINT, 0x02, 0x02, 0x00, 0x02, 0]);
        let shape = shape_of(&parse_interfaces(&b));
        let iap2 = shape.iap2.unwrap();
        assert_eq!(iap2.alt, 1);
        assert!(shape.ncm.is_none());
    }

    #[test]
    fn interrupt_on_iap2_interface_is_recorded() {
        let mut b = vec![9, DT_CONFIG, 0, 0, 1, 1, 0, 0xC0, 250];
        b.extend_from_slice(&[9, DT_INTERFACE, 0, 0, 3, 0xFF, 0xF0, 0x00, 0]);
        b.extend_from_slice(&[7, DT_ENDPOINT, 0x81, 0x02, 0x00, 0x02, 0]);
        b.extend_from_slice(&[7, DT_ENDPOINT, 0x02, 0x02, 0x00, 0x02, 0]);
        b.extend_from_slice(&[7, DT_ENDPOINT, 0x88, 0x03, 0x10, 0x00, 6]);
        let iap2 = shape_of(&parse_interfaces(&b)).iap2.unwrap();
        assert_eq!(iap2.interrupt_in, Some(0x88));
    }

    #[test]
    fn truncated_or_garbage_descriptors_never_panic() {
        let full = sample_blob();
        for cut in 0..full.len() {
            let _ = shape_of(&parse_interfaces(&full[..cut]));
        }
        let garbage = [0u8, 0, 1, 1, 255, 4, 0, 0];
        assert!(parse_interfaces(&garbage).is_empty());
        let bad_len = [200u8, DT_INTERFACE, 0, 0];
        assert!(parse_interfaces(&bad_len).is_empty());
    }

    #[test]
    fn no_vendor_interface_means_no_iap2() {
        let mut b = vec![9, DT_CONFIG, 0, 0, 1, 1, 0, 0xC0, 250];
        b.extend_from_slice(&[9, DT_INTERFACE, 0, 0, 0, 0x03, 0x00, 0x00, 0]);
        assert!(shape_of(&parse_interfaces(&b)).iap2.is_none());
    }

    #[test]
    fn quirks_are_added_and_existing_entries_kept() {
        let merged = merge_quirks("", &[SEED_CAR]);
        assert_eq!(merged, "8086:9999:ak");
        let merged = merge_quirks("1234:5678:x,8086:9999:k", &[SEED_CAR, (0x1111, 0x2222)]);
        assert_eq!(merged, "1234:5678:x,8086:9999:ka,1111:2222:ak");
        // Idempotent.
        assert_eq!(merge_quirks(&merged, &[SEED_CAR, (0x1111, 0x2222)]), merged);
    }

    #[test]
    fn iap2_prefers_the_iap2_class_over_alt_zero() {
        // FF/00/00 on alt 0 is listed first; FF/F0/00 on alt 1 must still win.
        let mut b = vec![9, DT_CONFIG, 0, 0, 2, 1, 0, 0xC0, 250];
        b.extend_from_slice(&[9, DT_INTERFACE, 0, 0, 2, 0xFF, 0x00, 0x00, 0]);
        b.extend_from_slice(&[7, DT_ENDPOINT, 0x81, 0x02, 0x00, 0x02, 0]);
        b.extend_from_slice(&[7, DT_ENDPOINT, 0x02, 0x02, 0x00, 0x02, 0]);
        b.extend_from_slice(&[9, DT_INTERFACE, 1, 1, 2, 0xFF, 0xF0, 0x00, 0]);
        b.extend_from_slice(&[7, DT_ENDPOINT, 0x83, 0x02, 0x00, 0x02, 0]);
        b.extend_from_slice(&[7, DT_ENDPOINT, 0x04, 0x02, 0x00, 0x02, 0]);
        let iap2 = shape_of(&parse_interfaces(&b)).iap2.unwrap();
        assert_eq!(iap2.interface, 1);
        assert_eq!(iap2.alt, 1);
        assert_eq!(iap2.bulk_in, 0x83);
    }

    #[test]
    fn quirks_keep_a_foreign_entry_and_add_every_car_in_one_string() {
        // Two cars plus a foreign entry: one merged string with all three.
        let merged = quirks_for_cars("1234:5678:x", &[(0x1111, 0x2222), (0x3333, 0x4444)]);
        let entries: Vec<&str> = merged.split(',').collect();
        assert_eq!(entries.len(), 4);
        assert!(entries.contains(&"1234:5678:x"));
        assert!(entries.contains(&"8086:9999:ak"));
        assert!(entries.contains(&"1111:2222:ak"));
        assert!(entries.contains(&"3333:4444:ak"));
        // A second pass changes nothing, so no write is needed.
        assert_eq!(
            quirks_for_cars(&merged, &[(0x1111, 0x2222), (0x3333, 0x4444)]),
            merged
        );
    }

    #[test]
    fn known_cars_file_round_trip_ignores_garbage() {
        let text = "8086:9999\n\nnot a car\nzz:12\n1111:2222\n8086:9999\n  3333:4444  \n";
        let cars = parse_known_cars(text);
        assert_eq!(
            cars,
            vec![(0x8086, 0x9999), (0x1111, 0x2222), (0x3333, 0x4444)]
        );
        assert_eq!(parse_known_cars(&serialize_known_cars(&cars)), cars);
        assert_eq!(serialize_known_cars(&[SEED_CAR]), "8086:9999\n");
    }

    #[test]
    fn interface_line_and_hex_dump_format() {
        let i = Interface {
            number: 2,
            alt: 1,
            class: (0xFF, 0xF0, 0),
            endpoints: vec![Endpoint {
                address: 0x81,
                attributes: 2,
                max_packet: 512,
                interval: 0,
            }],
        };
        assert_eq!(
            describe_interface(&i),
            "if 2 alt 1 class ff/f0/00 eps [0x81/attr0x02/mps512/int0]"
        );
        assert_eq!(hex_dump(&[0xAB, 0x01], 1024), "ab01");
        assert_eq!(hex_dump(&[1, 2, 3, 4], 2), "0102...(+2 bytes)");
    }
}
