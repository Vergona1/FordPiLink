//! Link packets: checksums, the packet codec and the resynchronising frame
//! reader (spec 02 §2.1-2.3 and §2.9).
//!
//! Everything here is pure: bytes in, frames out. The frame reader tolerates
//! any fragmentation of the input, leading garbage and zero padding.

use bytes::Bytes;

use crate::Iap2Error;

/// First two bytes of every link packet.
pub const PACKET_START: [u8; 2] = [0xFF, 0x5A];
/// The six-byte detect sequence (an iAP1-shaped frame, not an iAP2 packet).
pub const DETECT: [u8; 6] = [0xFF, 0x55, 0x02, 0x00, 0xEE, 0x10];
/// Length of the fixed packet header, including its own checksum.
pub const HEADER_LEN: usize = 9;
/// Largest value of the packet length field.
pub const MAX_PACKET_LEN: usize = u16::MAX as usize;
/// Largest payload that fits one packet by encoding.
pub const MAX_PAYLOAD_BY_ENCODING: usize = MAX_PACKET_LEN - HEADER_LEN - 1;

/// Control byte flags (spec 02 §2.3).
pub mod control {
    /// Link synchronisation payload present.
    pub const SYN: u8 = 0x80;
    /// Acknowledgement number valid.
    pub const ACK: u8 = 0x40;
    /// Extended acknowledgement payload present.
    pub const EAK: u8 = 0x20;
    /// Link reset.
    pub const RST: u8 = 0x10;
    /// Device sleep.
    pub const SLP: u8 = 0x08;
}

/// Two's complement of the byte sum: a checksum byte over `data` makes the
/// whole sequence sum to zero (spec 02 §2.2).
pub fn checksum(data: &[u8]) -> u8 {
    0u8.wrapping_sub(sum(data))
}

/// `true` when `data`, including its trailing checksum byte, sums to zero.
pub fn checksum_ok(data: &[u8]) -> bool {
    sum(data) == 0
}

fn sum(data: &[u8]) -> u8 {
    data.iter().fold(0u8, |acc, b| acc.wrapping_add(*b))
}

/// The fixed header of a link packet, without the length (which the codec
/// derives from the payload).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header {
    /// Control byte, see [`control`].
    pub control: u8,
    /// Packet sequence number.
    pub psn: u8,
    /// Packet acknowledgement number.
    pub pan: u8,
    /// Session id (0 for link-level packets).
    pub session: u8,
}

impl Header {
    /// `true` when any of `bit` is set in the control byte.
    pub const fn has(&self, bit: u8) -> bool {
        self.control & bit != 0
    }
}

/// One item the frame reader produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Frame {
    /// The six-byte detect sequence.
    Detect,
    /// A link packet. An empty payload makes it an ACK-only packet.
    Packet { header: Header, payload: Bytes },
    /// An iAP1 ("lingo") frame, all of its bytes. Not supported; reported.
    Iap1(Bytes),
}

/// Encodes one link packet as a single block for one USB transfer.
///
/// An empty payload produces the 9-byte form (never the 10-byte form).
pub fn encode(header: &Header, payload: &[u8]) -> Result<Bytes, Iap2Error> {
    if payload.len() > MAX_PAYLOAD_BY_ENCODING {
        return Err(Iap2Error::TooLarge {
            len: payload.len(),
            max: MAX_PAYLOAD_BY_ENCODING,
        });
    }
    let total = if payload.is_empty() {
        HEADER_LEN
    } else {
        HEADER_LEN + payload.len() + 1
    };
    let total_u16 = u16::try_from(total).map_err(|_| Iap2Error::Protocol("packet length"))?;
    let mut out = Vec::with_capacity(total);
    out.extend_from_slice(&PACKET_START);
    out.extend_from_slice(&total_u16.to_be_bytes());
    out.extend_from_slice(&[header.control, header.psn, header.pan, header.session]);
    let header_ck = checksum(&out[..8]);
    out.push(header_ck);
    if !payload.is_empty() {
        out.extend_from_slice(payload);
        out.push(checksum(payload));
    }
    Ok(Bytes::from(out))
}

/// Outcome of looking at the front of the buffer.
enum Step {
    /// A frame and the number of bytes it occupies.
    Frame(Frame, usize),
    /// Not enough bytes yet.
    NeedMore,
    /// Discard this many leading bytes and look again.
    Skip(usize),
}

/// Resynchronising frame reader. Feed it any byte chunks with [`push`]
/// and pull frames with [`next_frame`]. It never fails: bad bytes are
/// dropped one at a time until something valid appears.
///
/// [`push`]: FrameReader::push
/// [`next_frame`]: FrameReader::next_frame
#[derive(Debug, Default)]
pub struct FrameReader {
    buf: Vec<u8>,
    skipped: u64,
}

impl FrameReader {
    /// An empty reader.
    pub fn new() -> Self {
        Self::default()
    }

    /// Appends received bytes.
    ///
    /// A chunk that opens a new link (the detect sequence or a valid SYN)
    /// while a frame is still incomplete drops that frame: the car went away
    /// in the middle of it and its rest will never come. Without this, a cut
    /// packet would swallow the first bytes of the new link.
    pub fn push(&mut self, data: &[u8]) {
        if !self.buf.is_empty() && opens_link(data) && matches!(step(&self.buf), Step::NeedMore) {
            self.skipped += self.buf.len() as u64;
            self.buf.clear();
        }
        self.buf.extend_from_slice(data);
    }

    /// Number of bytes buffered but not yet consumed.
    pub fn buffered(&self) -> usize {
        self.buf.len()
    }

    /// Total number of bytes discarded while resynchronising.
    pub const fn skipped(&self) -> u64 {
        self.skipped
    }

    /// The next complete frame, or `None` when more bytes are needed.
    pub fn next_frame(&mut self) -> Option<Frame> {
        loop {
            match step(&self.buf) {
                Step::Frame(frame, used) => {
                    self.buf.drain(..used);
                    return Some(frame);
                }
                Step::NeedMore => return None,
                Step::Skip(n) => {
                    let n = n.max(1).min(self.buf.len());
                    self.buf.drain(..n);
                    self.skipped += n as u64;
                    if self.buf.is_empty() {
                        return None;
                    }
                }
            }
        }
    }
}

/// `true` when `data` begins with the detect sequence or with a complete SYN
/// whose checksums are right.
fn opens_link(data: &[u8]) -> bool {
    if data.starts_with(&DETECT) {
        return true;
    }
    data.starts_with(&PACKET_START)
        && matches!(
            step_packet(data),
            Step::Frame(Frame::Packet { header, payload }, _)
                if header.control == control::SYN && !payload.is_empty()
        )
}

/// Skips to the next `FF` that starts a sync word (`FF 5A` or `FF 55`),
/// keeping a trailing lone `FF` that may be the start of one.
fn resync(buf: &[u8], from: usize) -> Step {
    let mut i = from;
    while i < buf.len() {
        if buf[i] == 0xFF {
            match buf.get(i + 1) {
                Some(0x5A) | Some(0x55) => return Step::Skip(i),
                Some(_) => {}
                None => return Step::Skip(i),
            }
        }
        i += 1;
    }
    Step::Skip(buf.len())
}

fn step(buf: &[u8]) -> Step {
    if buf.is_empty() {
        return Step::NeedMore;
    }
    if buf[0] != 0xFF {
        return resync(buf, 0);
    }
    if buf.len() < 2 {
        return Step::NeedMore;
    }
    match buf[1] {
        0x55 => step_iap1_or_detect(buf),
        0x5A => step_packet(buf),
        _ => resync(buf, 1),
    }
}

fn step_iap1_or_detect(buf: &[u8]) -> Step {
    if buf.len() < DETECT.len() && DETECT.starts_with(buf) {
        return Step::NeedMore;
    }
    if buf.len() >= DETECT.len() && buf[..DETECT.len()] == DETECT {
        return Step::Frame(Frame::Detect, DETECT.len());
    }
    if buf.len() < 3 {
        return Step::NeedMore;
    }
    // iAP1: FF 55 LEN LINGO CMD ... CHECKSUM, LEN counts LINGO through the
    // last data byte (not the checksum), so the frame is LEN + 4 bytes.
    let len = usize::from(buf[2]);
    if len < 2 {
        return Step::Skip(1);
    }
    let total = len + 4;
    if buf.len() < total {
        return Step::NeedMore;
    }
    // A run that merely looks like iAP1 (inside a damaged packet, say) must
    // not be reported: LEN through the checksum sums to zero for real frames.
    if !checksum_ok(&buf[2..total]) {
        return Step::Skip(1);
    }
    Step::Frame(Frame::Iap1(Bytes::copy_from_slice(&buf[..total])), total)
}

fn step_packet(buf: &[u8]) -> Step {
    if buf.len() < HEADER_LEN {
        return Step::NeedMore;
    }
    if !checksum_ok(&buf[..HEADER_LEN]) {
        return Step::Skip(1);
    }
    let length = usize::from(u16::from_be_bytes([buf[2], buf[3]]));
    if length < HEADER_LEN {
        return Step::Skip(1);
    }
    let header = Header {
        control: buf[4],
        psn: buf[5],
        pan: buf[6],
        session: buf[7],
    };
    if length == HEADER_LEN {
        return Step::Frame(
            Frame::Packet {
                header,
                payload: Bytes::new(),
            },
            HEADER_LEN,
        );
    }
    if length == HEADER_LEN + 1 {
        // Empty payload with the checksum of nothing: accepted, never emitted.
        if buf.len() < length {
            return Step::NeedMore;
        }
        if buf[HEADER_LEN] != 0 {
            return Step::Skip(1);
        }
        return Step::Frame(
            Frame::Packet {
                header,
                payload: Bytes::new(),
            },
            length,
        );
    }
    if buf.len() < length {
        return Step::NeedMore;
    }
    if !checksum_ok(&buf[HEADER_LEN..length]) {
        return Step::Skip(1);
    }
    Step::Frame(
        Frame::Packet {
            header,
            payload: Bytes::copy_from_slice(&buf[HEADER_LEN..length - 1]),
        },
        length,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const SYN_JAGUAR: &[u8] = &[
        0xFF, 0x5A, 0x00, 0x1A, 0x80, 0x18, 0x00, 0x00, 0xF5, 0x01, 0x05, 0x10, 0x00, 0x01, 0xF4,
        0x00, 0xB0, 0x1E, 0x0A, 0x01, 0x00, 0x02, 0x02, 0x01, 0x01, 0x16,
    ];

    #[test]
    fn header_checksum_matches_spec_vector() {
        assert_eq!(
            checksum(&[0xFF, 0x5A, 0x00, 0x1A, 0x80, 0x18, 0x00, 0x00]),
            0xF5
        );
    }

    #[test]
    fn detect_sequence_checksum() {
        // Trailing checksum of FF 55 02 00 EE 10: the iAP1 checksum covers LEN..DATA.
        assert_eq!(checksum(&[0x02, 0x00, 0xEE]), 0x10);
    }

    #[test]
    fn encode_matches_spec_vectors() {
        let syn_ack = encode(
            &Header {
                control: 0xC0,
                psn: 0x00,
                pan: 0x18,
                session: 0,
            },
            &[
                0x01, 0x7F, 0xFF, 0xFF, 0x01, 0xF4, 0x00, 0xB0, 0x1E, 0x0A, 0x01, 0x00, 0x02, 0x02,
                0x01, 0x01,
            ],
        )
        .unwrap();
        assert_eq!(
            syn_ack.as_ref(),
            &[
                0xFF, 0x5A, 0x00, 0x1A, 0xC0, 0x00, 0x18, 0x00, 0xB5, 0x01, 0x7F, 0xFF, 0xFF, 0x01,
                0xF4, 0x00, 0xB0, 0x1E, 0x0A, 0x01, 0x00, 0x02, 0x02, 0x01, 0x01, 0xAE
            ]
        );
        let first_data = encode(
            &Header {
                control: 0x40,
                psn: 0x01,
                pan: 0x18,
                session: 0x01,
            },
            &[0x40, 0x40, 0x00, 0x06, 0x1D, 0x00],
        )
        .unwrap();
        assert_eq!(
            first_data.as_ref(),
            &[
                0xFF, 0x5A, 0x00, 0x10, 0x40, 0x01, 0x18, 0x01, 0x3D, 0x40, 0x40, 0x00, 0x06, 0x1D,
                0x00, 0x5D
            ]
        );
    }

    #[test]
    fn empty_ack_is_nine_bytes() {
        let ack = encode(
            &Header {
                control: 0x40,
                psn: 0x00,
                pan: 0x19,
                session: 0,
            },
            &[],
        )
        .unwrap();
        assert_eq!(
            ack.as_ref(),
            &[0xFF, 0x5A, 0x00, 0x09, 0x40, 0x00, 0x19, 0x00, 0x45]
        );
    }

    #[test]
    fn reader_decodes_spec_syn_and_detect() {
        let mut r = FrameReader::new();
        r.push(&DETECT);
        r.push(SYN_JAGUAR);
        assert_eq!(r.next_frame(), Some(Frame::Detect));
        match r.next_frame() {
            Some(Frame::Packet { header, payload }) => {
                assert_eq!(header.control, 0x80);
                assert_eq!(header.psn, 0x18);
                assert_eq!(payload.len(), 16);
                assert_eq!(payload[0], 0x01);
            }
            other => panic!("unexpected {other:?}"),
        }
        assert_eq!(r.next_frame(), None);
        assert_eq!(r.buffered(), 0);
    }

    #[test]
    fn reader_handles_byte_at_a_time_and_garbage() {
        let mut stream = vec![0x00, 0x13, 0xFF, 0x12];
        stream.extend_from_slice(&DETECT);
        stream.extend_from_slice(&[0x00, 0x00]); // HID zero padding
        stream.extend_from_slice(SYN_JAGUAR);
        let mut r = FrameReader::new();
        let mut frames = Vec::new();
        for b in stream {
            r.push(&[b]);
            while let Some(f) = r.next_frame() {
                frames.push(f);
            }
        }
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0], Frame::Detect);
        assert!(matches!(frames[1], Frame::Packet { .. }));
        assert!(r.skipped() >= 6);
    }

    #[test]
    fn length_ten_empty_payload_accepted_length_nine_ack() {
        // Spec vector 5: length 10 with trailing 00 = empty payload.
        let mut r = FrameReader::new();
        r.push(&[0xFF, 0x5A, 0x00, 0x0A, 0x40, 0x07, 0x06, 0x02, 0x4E, 0x00]);
        match r.next_frame() {
            Some(Frame::Packet { header, payload }) => {
                assert_eq!(header.control, 0x40);
                assert!(payload.is_empty());
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn bad_header_checksum_is_skipped() {
        let mut bad = SYN_JAGUAR.to_vec();
        bad[8] ^= 0x01;
        let mut r = FrameReader::new();
        r.push(&bad);
        assert_eq!(r.next_frame(), None);
    }

    #[test]
    fn bad_payload_checksum_is_skipped_then_recovers() {
        let mut bad = SYN_JAGUAR.to_vec();
        let last = bad.len() - 1;
        bad[last] ^= 0x40;
        let mut r = FrameReader::new();
        r.push(&bad);
        r.push(&DETECT);
        assert_eq!(r.next_frame(), Some(Frame::Detect));
    }

    #[test]
    fn iap1_frame_is_reported() {
        // FF 55 LEN=3 LINGO=00 CMD=EE? use length 3: LINGO, CMD, one data byte, then checksum.
        let frame = [0xFF, 0x55, 0x03, 0x00, 0x27, 0x01, 0xD5];
        let mut r = FrameReader::new();
        r.push(&frame);
        assert_eq!(
            r.next_frame(),
            Some(Frame::Iap1(Bytes::copy_from_slice(&frame)))
        );
    }

    #[test]
    fn iap1_shaped_run_with_bad_checksum_is_not_reported() {
        // The payload of a damaged packet holds an iAP1-looking run whose
        // checksum is wrong. It must be skipped, and the detect after it read.
        let mut r = FrameReader::new();
        r.push(&[0xFF, 0x55, 0x03, 0x00, 0x27, 0x01, 0x00]);
        r.push(&DETECT);
        assert_eq!(r.next_frame(), Some(Frame::Detect));
        assert_eq!(r.next_frame(), None);
    }

    #[test]
    fn damaged_packet_with_iap1_bytes_in_payload_yields_only_the_valid_packet() {
        let payload = [0x40, 0x40, 0x00, 0x06, 0x1D, 0x01];
        let mut bad = encode(
            &Header {
                control: 0x40,
                psn: 0x19,
                pan: 0,
                session: 1,
            },
            &payload,
        )
        .unwrap()
        .to_vec();
        let last = bad.len() - 1;
        bad[last] ^= 0x40;
        let mut stream = bad;
        stream.extend_from_slice(&[0xFF, 0x55, 0x03, 0x00, 0x27, 0x01, 0x00]);
        let good = encode(
            &Header {
                control: 0x40,
                psn: 0x1A,
                pan: 0,
                session: 1,
            },
            &payload,
        )
        .unwrap();
        stream.extend_from_slice(&good);
        let mut r = FrameReader::new();
        r.push(&stream);
        let mut frames = Vec::new();
        while let Some(f) = r.next_frame() {
            frames.push(f);
        }
        assert_eq!(frames.len(), 1);
        assert!(matches!(
            &frames[0],
            Frame::Packet { header, .. } if header.psn == 0x1A
        ));
    }

    #[test]
    fn a_new_link_drops_the_cut_packet_before_it() {
        // The car vanished after the first 12 bytes of a long packet.
        let header = Header {
            control: control::ACK,
            psn: 0x20,
            pan: 1,
            session: 1,
        };
        let long = encode(&header, &[0x11; 2000]).unwrap();
        for opening in [&DETECT[..], SYN_JAGUAR] {
            let mut reader = FrameReader::new();
            reader.push(&long[..12]);
            assert!(reader.next_frame().is_none());
            reader.push(opening);
            assert!(reader.next_frame().is_some(), "the new link is seen");
            assert_eq!(reader.skipped(), 12);
        }
        // A complete frame that was not read yet is not dropped.
        let mut reader = FrameReader::new();
        reader.push(SYN_JAGUAR);
        reader.push(&DETECT);
        assert!(matches!(reader.next_frame(), Some(Frame::Packet { .. })));
        assert_eq!(reader.next_frame(), Some(Frame::Detect));
        // The rest of a split packet is not mistaken for a new link.
        let mut reader = FrameReader::new();
        reader.push(&long[..512]);
        reader.push(&long[512..]);
        assert!(matches!(reader.next_frame(), Some(Frame::Packet { .. })));
    }

    #[test]
    fn oversized_payload_is_rejected() {
        let big = vec![0u8; MAX_PAYLOAD_BY_ENCODING + 1];
        let err = encode(
            &Header {
                control: 0x40,
                psn: 0,
                pan: 0,
                session: 1,
            },
            &big,
        );
        assert!(matches!(err, Err(Iap2Error::TooLarge { .. })));
    }

    #[test]
    fn every_psn_value_encodes_and_decodes() {
        for psn in 0..=255u8 {
            let bytes = encode(
                &Header {
                    control: 0x40,
                    psn,
                    pan: psn.wrapping_add(3),
                    session: 1,
                },
                &[1, 2, 3],
            )
            .unwrap();
            let mut r = FrameReader::new();
            r.push(&bytes);
            match r.next_frame() {
                Some(Frame::Packet { header, payload }) => {
                    assert_eq!(header.psn, psn);
                    assert_eq!(&payload[..], &[1, 2, 3]);
                }
                other => panic!("unexpected {other:?}"),
            }
        }
    }
}
