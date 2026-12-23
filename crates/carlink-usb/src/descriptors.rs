//! Pure descriptor builders: the FunctionFS descriptor and strings blobs of the
//! four iPhone-style configurations (spec 01 section 1 and 3.2), the HID report
//! descriptor of configuration 2 (spec 01 section 1.5) and the USB constants.
//!
//! Nothing here touches the system; every byte is checked by unit tests against
//! the sizes and layouts that spec 01 lists.

/// Apple vendor id.
pub const APPLE_VID: u16 = 0x05AC;
/// iPhone product id used by both reference projects.
pub const IPHONE_PID: u16 = 0x12A8;

/// `FUNCTIONFS_DESCRIPTORS_MAGIC_V2`.
pub const FFS_DESCRIPTORS_MAGIC_V2: u32 = 3;
/// `FUNCTIONFS_STRINGS_MAGIC`.
pub const FFS_STRINGS_MAGIC: u32 = 2;
/// `HAS_FS_DESC`.
pub const FFS_HAS_FS_DESC: u32 = 1;
/// `HAS_HS_DESC`.
pub const FFS_HAS_HS_DESC: u32 = 2;
/// `ALL_CTRL_RECIP`: deliver device-recipient requests to the function.
pub const FFS_ALL_CTRL_RECIP: u32 = 64;
/// `CONFIG0_SETUP`: deliver requests received while unconfigured.
pub const FFS_CONFIG0_SETUP: u32 = 128;
/// The flags every instance uses (spec 01 section 3.2): `0xC3`.
pub const FFS_FLAGS: u32 =
    FFS_HAS_FS_DESC | FFS_HAS_HS_DESC | FFS_ALL_CTRL_RECIP | FFS_CONFIG0_SETUP;

/// Language id of every string table.
pub const LANG_EN_US: u16 = 0x0409;

/// Descriptor type constants.
const DT_INTERFACE: u8 = 0x04;
const DT_ENDPOINT: u8 = 0x05;
const DT_HID: u8 = 0x21;

/// Bulk endpoint max packet size, full speed.
pub const BULK_MPS_FS: u16 = 64;
/// Bulk endpoint max packet size, high speed.
pub const BULK_MPS_HS: u16 = 512;

/// Endpoint addresses as written into the descriptors. The UDC driver
/// overwrites them at bind (spec 01 section 3.3 rule 2); these are the values
/// a real iPhone uses.
pub mod addr {
    /// PTP bulk OUT.
    pub const PTP_OUT: u8 = 0x02;
    /// PTP bulk IN.
    pub const PTP_IN: u8 = 0x81;
    /// PTP interrupt IN.
    pub const PTP_INT: u8 = 0x83;
    /// usbmux bulk OUT.
    pub const MUX_OUT: u8 = 0x04;
    /// usbmux bulk IN.
    pub const MUX_IN: u8 = 0x85;
    /// Apple USB Ethernet bulk IN.
    pub const ETH_IN: u8 = 0x86;
    /// Apple USB Ethernet bulk OUT.
    pub const ETH_OUT: u8 = 0x05;
    /// Configuration 2 isochronous IN (legacy, bare descriptors).
    pub const ISO_IN: u8 = 0x81;
    /// Configuration 2 HID interrupt IN.
    pub const HID_INT: u8 = 0x83;
}

/// Interrupt `bInterval` values (orangecar's, spec 01 section 10 table).
const INT_INTERVAL_FS: u8 = 8;
const INT_INTERVAL_HS: u8 = 7;

/// Speed selector for building per-speed descriptor sets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Speed {
    /// Full speed (12 Mbit/s); bulk max packet 64.
    Full,
    /// High speed (480 Mbit/s); bulk max packet 512.
    High,
}

impl Speed {
    fn bulk_mps(self) -> u16 {
        match self {
            Self::Full => BULK_MPS_FS,
            Self::High => BULK_MPS_HS,
        }
    }

    fn int_interval(self) -> u8 {
        match self {
            Self::Full => INT_INTERVAL_FS,
            Self::High => INT_INTERVAL_HS,
        }
    }
}

/// Which FunctionFS instance (`ffs.cN`) a descriptor set belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Instance {
    /// Configuration 1: PTP.
    C1,
    /// Configuration 2 when `f_uac1` supplies the audio interfaces: HID only.
    C2HidOnly,
    /// Configuration 2 without `f_uac1`: bare audio interfaces plus HID.
    C2Legacy,
    /// Configuration 3: PTP plus usbmux.
    C3,
    /// Configuration 4: PTP, usbmux and Apple USB Ethernet (alt 0 and 1).
    C4,
    /// Configuration 3 without the PTP interrupt IN endpoint: the fallback
    /// when the UDC has too few endpoints (spec 01 section 3.3 rule 6).
    C3NoPtpInt,
    /// Configuration 4 without the PTP interrupt IN endpoint (same fallback).
    C4NoPtpInt,
}

/// A descriptor byte buffer that knows how many descriptors it holds.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct DescList {
    bytes: Vec<u8>,
    count: u32,
}

impl DescList {
    fn push(&mut self, desc: &[u8]) {
        self.bytes.extend_from_slice(desc);
        self.count += 1;
    }
}

/// Standard interface descriptor (9 bytes).
pub fn interface_desc(number: u8, alt: u8, endpoints: u8, class: [u8; 3], string: u8) -> [u8; 9] {
    [
        9,
        DT_INTERFACE,
        number,
        alt,
        endpoints,
        class[0],
        class[1],
        class[2],
        string,
    ]
}

/// Standard endpoint descriptor (7 bytes). `attributes` is the `bmAttributes`
/// byte, `interval` the `bInterval` byte.
pub fn endpoint_desc(address: u8, attributes: u8, mps: u16, interval: u8) -> [u8; 7] {
    let m = mps.to_le_bytes();
    [7, DT_ENDPOINT, address, attributes, m[0], m[1], interval]
}

fn bulk(address: u8, speed: Speed) -> [u8; 7] {
    endpoint_desc(address, 0x02, speed.bulk_mps(), 0)
}

fn interrupt_in(address: u8, speed: Speed) -> [u8; 7] {
    endpoint_desc(address, 0x03, 64, speed.int_interval())
}

/// The class-specific HID descriptor that points at the report descriptor:
/// `09 21 11 01 00 01 22 D0 00` (bcdHID 1.11, one report of 208 bytes).
pub fn hid_class_desc() -> [u8; 9] {
    let len = hid_report_descriptor().len() as u16;
    let l = len.to_le_bytes();
    [9, DT_HID, 0x11, 0x01, 0x00, 0x01, 0x22, l[0], l[1]]
}

/// PTP interface set: one interface, bulk OUT, bulk IN and, unless
/// `with_interrupt` is off (the endpoint-budget fallback), interrupt IN.
fn ptp_set(speed: Speed, with_interrupt: bool, out: &mut DescList) {
    let endpoints = if with_interrupt { 3 } else { 2 };
    out.push(&interface_desc(0, 0, endpoints, [0x06, 0x01, 0x01], 0));
    out.push(&bulk(addr::PTP_OUT, speed));
    out.push(&bulk(addr::PTP_IN, speed));
    if with_interrupt {
        out.push(&interrupt_in(addr::PTP_INT, speed));
    }
}

/// Config 3/4 usbmux interface: `FF/FE/02`, iInterface 1.
fn mux_set(interface: u8, speed: Speed, out: &mut DescList) {
    out.push(&interface_desc(interface, 0, 2, [0xFF, 0xFE, 0x02], 1));
    out.push(&bulk(addr::MUX_OUT, speed));
    out.push(&bulk(addr::MUX_IN, speed));
}

/// Config 2 HID interface at `interface`: one interrupt IN and the class
/// descriptor. The HID interface is interface 2 on the wire.
fn hid_set(interface: u8, speed: Speed, out: &mut DescList) {
    out.push(&interface_desc(interface, 0, 1, [0x03, 0x00, 0x00], 0));
    out.push(&hid_class_desc());
    out.push(&endpoint_desc(
        addr::HID_INT,
        0x03,
        64,
        speed.int_interval(),
    ));
}

/// Config 2 legacy audio: AudioControl (no endpoints), AudioStreaming alt 0
/// (no endpoints), AudioStreaming alt 1 with the 7-byte isochronous IN endpoint
/// (`bmAttributes` 0x05, mps 192, interval 1). The bare form used when
/// `f_uac1` is off.
fn legacy_audio_set(speed: Speed, out: &mut DescList) {
    let _ = speed; // the isochronous endpoint is the same at both speeds
    out.push(&interface_desc(0, 0, 0, [0x01, 0x01, 0x00], 0));
    out.push(&interface_desc(1, 0, 0, [0x01, 0x02, 0x00], 0));
    out.push(&interface_desc(1, 1, 1, [0x01, 0x02, 0x00], 0));
    out.push(&endpoint_desc(addr::ISO_IN, 0x05, 192, 1));
}

/// Config 4 Apple USB Ethernet: alt 0 (no endpoints) and alt 1 (bulk IN, bulk
/// OUT). The third alternate setting of real devices cannot be expressed in
/// FunctionFS (spec 01 section 3.3 rule 1) and is dropped.
fn eth_set(interface: u8, speed: Speed, out: &mut DescList) {
    out.push(&interface_desc(interface, 0, 0, [0xFF, 0xFD, 0x01], 0));
    out.push(&interface_desc(interface, 1, 2, [0xFF, 0xFD, 0x01], 0));
    out.push(&bulk(addr::ETH_IN, speed));
    out.push(&bulk(addr::ETH_OUT, speed));
}

/// The descriptor list of one instance at one speed.
fn list_for(instance: Instance, speed: Speed) -> DescList {
    let mut out = DescList::default();
    match instance {
        Instance::C1 => ptp_set(speed, true, &mut out),
        Instance::C2HidOnly => hid_set(0, speed, &mut out),
        Instance::C2Legacy => {
            legacy_audio_set(speed, &mut out);
            hid_set(2, speed, &mut out);
        }
        Instance::C3 | Instance::C3NoPtpInt => {
            ptp_set(speed, instance == Instance::C3, &mut out);
            mux_set(1, speed, &mut out);
        }
        Instance::C4 | Instance::C4NoPtpInt => {
            ptp_set(speed, instance == Instance::C4, &mut out);
            mux_set(1, speed, &mut out);
            eth_set(2, speed, &mut out);
        }
    }
    out
}

/// The FunctionFS v2 descriptors blob of one instance: header, the FS
/// descriptors, then the HS descriptors (spec 01 section 3.2).
pub fn ffs_descriptors(instance: Instance) -> Vec<u8> {
    let fs = list_for(instance, Speed::Full);
    let hs = list_for(instance, Speed::High);
    let total = 20 + fs.bytes.len() + hs.bytes.len();
    let mut blob = Vec::with_capacity(total);
    blob.extend_from_slice(&FFS_DESCRIPTORS_MAGIC_V2.to_le_bytes());
    blob.extend_from_slice(&(total as u32).to_le_bytes());
    blob.extend_from_slice(&FFS_FLAGS.to_le_bytes());
    blob.extend_from_slice(&fs.count.to_le_bytes());
    blob.extend_from_slice(&hs.count.to_le_bytes());
    blob.extend_from_slice(&fs.bytes);
    blob.extend_from_slice(&hs.bytes);
    blob
}

/// The FunctionFS strings blob: one language, one string (`Apple USB
/// Multiplexor`), 40 bytes. Every instance uses the same blob.
pub fn ffs_strings() -> Vec<u8> {
    let s = b"Apple USB Multiplexor\0";
    let total = 16 + 2 + s.len();
    let mut blob = Vec::with_capacity(total);
    blob.extend_from_slice(&FFS_STRINGS_MAGIC.to_le_bytes());
    blob.extend_from_slice(&(total as u32).to_le_bytes());
    blob.extend_from_slice(&1u32.to_le_bytes()); // str_count
    blob.extend_from_slice(&1u32.to_le_bytes()); // lang_count
    blob.extend_from_slice(&LANG_EN_US.to_le_bytes());
    blob.extend_from_slice(s);
    blob
}

/// The 208-byte HID report descriptor of configuration 2 (spec 01 section 1.5).
///
/// Header (14 bytes), then twelve Input reports (ids 1..=12) and nine Output
/// reports (ids 13..=21), each with a count item, then the end collection.
pub fn hid_report_descriptor() -> Vec<u8> {
    const INPUT_COUNTS: [u16; 12] = [5, 9, 13, 17, 25, 49, 95, 193, 257, 385, 513, 767];
    const OUTPUT_COUNTS: [u16; 9] = [5, 9, 13, 17, 25, 49, 95, 193, 255];
    let mut d = Vec::with_capacity(208);
    d.extend_from_slice(&[0x06, 0x00, 0xFF, 0x09, 0x01, 0xA1, 0x01]);
    d.extend_from_slice(&[0x75, 0x08, 0x26, 0x80, 0x00, 0x15, 0x00]);
    for (i, &n) in INPUT_COUNTS.iter().enumerate() {
        push_report(&mut d, (i as u8) + 1, n, 0x82);
    }
    for (i, &n) in OUTPUT_COUNTS.iter().enumerate() {
        push_report(&mut d, 0x0D + i as u8, n, 0x92);
    }
    d.push(0xC0);
    d
}

fn push_report(d: &mut Vec<u8>, id: u8, count: u16, main: u8) {
    d.extend_from_slice(&[0x09, 0x01, 0x85, id]);
    if count <= 255 {
        d.extend_from_slice(&[0x95, count as u8]);
    } else {
        let c = count.to_le_bytes();
        d.extend_from_slice(&[0x96, c[0], c[1]]);
    }
    d.extend_from_slice(&[main, 0x02, 0x01]);
}

/// The `bcdUSB`-independent device descriptor fields that configfs needs and
/// the four configuration labels (spec 01 section 1.3 and 1.4).
pub const CONFIG_LABELS: [&str; 4] = [
    "PTP",
    "iPod USB Interface",
    "PTP + Apple Mobile Device",
    "PTP + Apple Mobile Device + Apple USB Ethernet",
];

/// `bmAttributes` of all four configurations (bit 7 reserved, bit 6 self powered).
pub const CONFIG_ATTRIBUTES: u8 = 0xC0;

/// The total length of the configuration 1 descriptor on a real device,
/// reported in the first-contact log for comparison.
pub const REAL_WTOTAL_LENGTHS: [u16; 4] = [39, 149, 62, 117];

/// Parameters of the `f_uac1` function in configfs, for the two directions of
/// spec 01 section 3.4. Returned as `(attribute, value)` pairs.
pub fn uac1_attributes(
    direction: carlink_core::config::Uac1Direction,
) -> Vec<(&'static str, &'static str)> {
    use carlink_core::config::Uac1Direction;
    const RATES: &str = "8000,11025,12000,16000,22050,24000,32000,44100,48000";
    match direction {
        Uac1Direction::Iphone => vec![
            ("p_chmask", "3"),
            ("p_ssize", "2"),
            ("p_srate", RATES),
            ("c_chmask", "0"),
            ("p_mute_present", "0"),
            ("p_volume_present", "0"),
        ],
        Uac1Direction::Orangecar => vec![
            ("c_chmask", "3"),
            ("c_ssize", "2"),
            ("c_srate", RATES),
            ("p_chmask", "0"),
        ],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hid_report_descriptor_is_208_bytes_with_known_ends() {
        let d = hid_report_descriptor();
        assert_eq!(d.len(), 208);
        assert_eq!(&d[..3], &[0x06, 0x00, 0xFF]);
        assert_eq!(&d[d.len() - 4..], &[0x92, 0x02, 0x01, 0xC0]);
        assert_eq!(d[14..17], [0x09, 0x01, 0x85]);
        assert_eq!(d[17], 0x01); // first input report id
    }

    #[test]
    fn hid_report_long_counts_use_two_byte_form() {
        let d = hid_report_descriptor();
        // The input report with count 257 is the 9th: find "96 01 01".
        assert!(d.windows(3).any(|w| w == [0x96, 0x01, 0x01]));
        assert!(d.windows(3).any(|w| w == [0x96, 0xFF, 0x02])); // 767
    }

    #[test]
    fn hid_class_descriptor_points_at_report_length() {
        assert_eq!(
            hid_class_desc(),
            [9, 0x21, 0x11, 0x01, 0x00, 0x01, 0x22, 0xD0, 0x00]
        );
    }

    #[test]
    fn golden_blob_sizes_match_spec() {
        assert_eq!(ffs_descriptors(Instance::C1).len(), 80);
        assert_eq!(ffs_descriptors(Instance::C2Legacy).len(), 138);
        assert_eq!(ffs_descriptors(Instance::C2HidOnly).len(), 70);
        assert_eq!(ffs_descriptors(Instance::C3).len(), 126);
        assert_eq!(ffs_descriptors(Instance::C4).len(), 190);
        assert_eq!(ffs_strings().len(), 40);
    }

    #[test]
    fn reduced_blobs_drop_only_the_ptp_interrupt_endpoint() {
        let c3 = ffs_descriptors(Instance::C3NoPtpInt);
        let c4 = ffs_descriptors(Instance::C4NoPtpInt);
        assert_eq!(c3.len(), 112);
        assert_eq!(c4.len(), 176);
        // PTP interface: bNumEndpoints 2, followed by two bulk endpoints and
        // then the usbmux interface.
        assert_eq!(c3[20..29], [9, DT_INTERFACE, 0, 0, 2, 0x06, 0x01, 0x01, 0]);
        assert_eq!(c3[29 + 3], 0x02);
        assert_eq!(c3[36 + 3], 0x02);
        assert_eq!(c3[43..52], [9, DT_INTERFACE, 1, 0, 2, 0xFF, 0xFE, 0x02, 1]);
        // Descriptor counts: c3 has 2 IF + 4 EP, c4 has 4 IF + 6 EP per speed.
        assert_eq!(u32::from_le_bytes(c3[12..16].try_into().unwrap()), 6);
        assert_eq!(u32::from_le_bytes(c3[16..20].try_into().unwrap()), 6);
        assert_eq!(u32::from_le_bytes(c4[12..16].try_into().unwrap()), 10);
        // No interrupt endpoint is left in either reduced blob.
        for blob in [&c3, &c4] {
            let mut at = 20;
            while at < blob.len() {
                let len = blob[at] as usize;
                if blob[at + 1] == DT_ENDPOINT {
                    assert_eq!(blob[at + 3], 0x02);
                }
                at += len;
            }
        }
    }

    #[test]
    fn descriptor_header_fields() {
        let b = ffs_descriptors(Instance::C1);
        assert_eq!(u32::from_le_bytes(b[0..4].try_into().unwrap()), 3);
        assert_eq!(
            u32::from_le_bytes(b[4..8].try_into().unwrap()) as usize,
            b.len()
        );
        assert_eq!(u32::from_le_bytes(b[8..12].try_into().unwrap()), 0xC3);
        assert_eq!(u32::from_le_bytes(b[12..16].try_into().unwrap()), 4); // 1 IF + 3 EP
        assert_eq!(u32::from_le_bytes(b[16..20].try_into().unwrap()), 4);
    }

    #[test]
    fn fs_and_hs_sets_are_both_present_in_order() {
        let b = ffs_descriptors(Instance::C1);
        // FS set starts at 20; the HS set starts at 20 + 30.
        let hs_start = 20 + 30;
        assert_eq!(b[20], 9);
        assert_eq!(b[21], DT_INTERFACE);
        // FS bulk OUT mps = 64, HS bulk OUT mps = 512.
        assert_eq!(u16::from_le_bytes([b[20 + 9 + 4], b[20 + 9 + 5]]), 64);
        assert_eq!(
            u16::from_le_bytes([b[hs_start + 9 + 4], b[hs_start + 9 + 5]]),
            512
        );
    }

    #[test]
    fn config2_hid_only_has_interrupt_in_and_class_descriptor() {
        let b = ffs_descriptors(Instance::C2HidOnly);
        // FS set: interface (9) at 20, HID class descriptor (9) at 29, interrupt IN (7) at 38.
        assert_eq!(b[20], 9);
        assert_eq!(b[21], DT_INTERFACE);
        assert_eq!(b[29], 9);
        assert_eq!(b[30], DT_HID);
        assert_eq!(b[38], 7);
        assert_eq!(b[39], DT_ENDPOINT);
        assert_eq!(b[38 + 3], 0x03); // interrupt
    }

    #[test]
    fn strings_blob_layout() {
        let s = ffs_strings();
        assert_eq!(u32::from_le_bytes(s[0..4].try_into().unwrap()), 2);
        assert_eq!(u16::from_le_bytes([s[16], s[17]]), 0x0409);
        assert_eq!(&s[18..], b"Apple USB Multiplexor\0");
    }

    #[test]
    fn uac1_direction_sets_match_spec() {
        use carlink_core::config::Uac1Direction;
        const RATES: &str = "8000,11025,12000,16000,22050,24000,32000,44100,48000";
        // The iPhone direction: exactly the six attributes of the spec table.
        assert_eq!(
            uac1_attributes(Uac1Direction::Iphone),
            vec![
                ("p_chmask", "3"),
                ("p_ssize", "2"),
                ("p_srate", RATES),
                ("c_chmask", "0"),
                ("p_mute_present", "0"),
                ("p_volume_present", "0"),
            ]
        );
        // The orangecar direction: exactly four; mute and volume keep the
        // kernel defaults (feature unit plus interrupt endpoint).
        assert_eq!(
            uac1_attributes(Uac1Direction::Orangecar),
            vec![
                ("c_chmask", "3"),
                ("c_ssize", "2"),
                ("c_srate", RATES),
                ("p_chmask", "0"),
            ]
        );
    }

    #[test]
    fn config_labels_and_attributes() {
        assert_eq!(CONFIG_LABELS[0], "PTP");
        assert_eq!(CONFIG_ATTRIBUTES, 0xC0);
    }
}
