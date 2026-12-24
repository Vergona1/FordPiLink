//! CDC-NCM 1.0 network transfer block framing (NTB-16 and NTB-32), pure.
//!
//! The encoder packs Ethernet frames into one NTB for the car's bulk OUT
//! endpoint; the decoder unpacks an NTB received on bulk IN. Both check every
//! length and offset against the buffer, because the car is untrusted input:
//! a malformed block is an error, never a panic and never an out-of-range read.
//!
//! Layout (NCM 1.0, section 3):
//!
//! ```text
//! NTH (header)  | NDP (index table: (index, length) pairs, zero terminated) | datagrams
//! ```
//!
//! Datagrams start on 4-byte boundaries, or where the device's `wNdpOutDivisor`
//! and `wNdpOutPayloadRemainder` ask for them
//! ([`NtbParameters::datagram_alignment`]). The encoder writes the NDP after the
//! NTH, at the first offset that satisfies the device's `wNdpOutAlignment`
//! (4 by default, which puts it directly after the NTH), so the datagram
//! offsets are known once the frame count is.

use bytes::{BufMut, Bytes, BytesMut};

/// `NCMH` little-endian (NTH-16 signature).
pub const NTH16_SIG: u32 = 0x484D_434E;
/// `ncmh` little-endian (NTH-32 signature).
pub const NTH32_SIG: u32 = 0x686D_636E;
/// `NCM0` little-endian (NDP-16 signature, no CRC).
pub const NDP16_SIG: u32 = 0x304D_434E;
/// `NCM1` little-endian (NDP-16 signature with CRC).
pub const NDP16_SIG_CRC: u32 = 0x314D_434E;
/// `ncm0` little-endian (NDP-32 signature).
pub const NDP32_SIG: u32 = 0x306D_636E;
/// `ncm1` little-endian (NDP-32 signature with CRC).
pub const NDP32_SIG_CRC: u32 = 0x316D_636E;

/// NTH-16 length.
pub const NTH16_LEN: usize = 12;
/// NTH-32 length.
pub const NTH32_LEN: usize = 16;
/// NDP-16 header length (signature, length, next index).
pub const NDP16_HEADER_LEN: usize = 8;
/// NDP-32 header length (signature, length, reserved, next index, reserved).
pub const NDP32_HEADER_LEN: usize = 16;
/// Upper bound of NDP blocks walked in one NTB (guards against index cycles).
const MAX_NDP_CHAIN: usize = 64;

/// Largest block the 16-bit NTB-16 length can describe.
pub const NTB16_MAX: u32 = 0xFFFF;
/// NTB-16 used for `ncm_*_ntb_max` below 64 KiB, NTB-32 otherwise.
pub const NTB_DEFAULT_MAX: u32 = 16_384;

/// Errors from decoding an NTB.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum NcmError {
    /// The block is shorter than its headers.
    #[error("NTB shorter than its header")]
    TooShort,
    /// Neither an NTH-16 nor an NTH-32 signature.
    #[error("bad NTH signature")]
    BadNthSignature,
    /// The NDP signature is not `NCM0`/`NCM1` (or the 32-bit form).
    #[error("bad NDP signature")]
    BadNdpSignature,
    /// A length field points outside the block.
    #[error("length or offset outside the block")]
    OutOfRange,
    /// The NDP chain loops or is longer than the limit.
    #[error("NDP chain too long or cyclic")]
    NdpChain,
    /// The header length or block length is inconsistent with the buffer.
    #[error("inconsistent block length")]
    BadBlockLength,
}

/// Which NTB width to produce.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NtbFormat {
    /// 16-bit lengths and offsets.
    Ntb16,
    /// 32-bit lengths and offsets.
    Ntb32,
}

impl NtbFormat {
    /// The NTB width for a configured maximum: 16-bit when it fits. The host
    /// bridge does not use this for transmit: it always encodes NTB-16, because
    /// NTB-32 is never negotiated with `SET_NTB_FORMAT`.
    pub fn for_max(max: u32) -> Self {
        if max <= NTB16_MAX {
            Self::Ntb16
        } else {
            Self::Ntb32
        }
    }

    fn nth_len(self) -> usize {
        match self {
            Self::Ntb16 => NTH16_LEN,
            Self::Ntb32 => NTH32_LEN,
        }
    }

    fn ndp_header_len(self) -> usize {
        match self {
            Self::Ntb16 => NDP16_HEADER_LEN,
            Self::Ntb32 => NDP32_HEADER_LEN,
        }
    }

    /// Bytes per (index, length) entry.
    fn entry_len(self) -> usize {
        match self {
            Self::Ntb16 => 4,
            Self::Ntb32 => 8,
        }
    }
}

/// The first offset at or after `n` with `offset % divisor == remainder`.
/// `divisor` is a power of two and `remainder` is below it.
fn place(n: usize, divisor: usize, remainder: usize) -> usize {
    n + (remainder.wrapping_sub(n) & (divisor - 1))
}

/// Rounds `n` up to a multiple of `alignment`, which is a power of two.
fn align_up(n: usize, alignment: usize) -> usize {
    (n + alignment - 1) & !(alignment - 1)
}

/// NDP alignment used when the device gave none or an unusable one.
pub const NDP_ALIGNMENT_DEFAULT: u16 = 4;
/// Largest NDP alignment accepted from a device.
pub const NDP_ALIGNMENT_MAX: u16 = 64;
/// Length of an Ethernet header: the payload of a datagram starts this far in.
const ETHERNET_HEADER_LEN: u16 = 14;
/// Datagrams per block when the device gave no `wNtbOutMaxDatagrams`, and the
/// most the bridge puts in one block (the limit of the Linux `cdc_ncm` driver).
pub const MAX_DATAGRAMS: u16 = 40;

/// Whether `divisor` is a power of two in the range the encoder accepts.
fn usable_divisor(divisor: u16) -> bool {
    divisor.is_power_of_two() && (NDP_ALIGNMENT_DEFAULT..=NDP_ALIGNMENT_MAX).contains(&divisor)
}

/// Packs Ethernet frames into one NTB, up to `max` bytes.
#[derive(Debug)]
pub struct NcmEncoder {
    format: NtbFormat,
    max: usize,
    /// Bulk OUT max packet size; a block that is an exact multiple of it gets
    /// one zero byte appended so the device sees a short packet (0 = no padding).
    max_packet: usize,
    /// The device's `wNdpOutAlignment`: the NDP starts on a multiple of it.
    ndp_alignment: usize,
    /// Every datagram starts at a block offset with
    /// `offset % datagram_divisor == datagram_remainder`.
    datagram_divisor: usize,
    datagram_remainder: usize,
    /// Most datagrams in one block (0 = no limit).
    max_datagrams: usize,
    sequence: u16,
    /// Datagram bytes; each frame starts on a multiple of `datagram_divisor`
    /// relative to the start of the datagram area, which carries the remainder.
    body: BytesMut,
    /// (offset in `body`, length) per frame.
    entries: Vec<(usize, usize)>,
}

impl NcmEncoder {
    /// An empty encoder producing blocks of at most `max` bytes. An NTB-16 block
    /// is capped at 65535 bytes whatever `max` says.
    pub fn new(format: NtbFormat, max: u32) -> Self {
        let cap = match format {
            NtbFormat::Ntb16 => NTB16_MAX as usize,
            NtbFormat::Ntb32 => usize::MAX,
        };
        Self {
            format,
            max: (max as usize).min(cap),
            max_packet: 0,
            ndp_alignment: usize::from(NDP_ALIGNMENT_DEFAULT),
            datagram_divisor: usize::from(NDP_ALIGNMENT_DEFAULT),
            datagram_remainder: 0,
            max_datagrams: 0,
            sequence: 0,
            body: BytesMut::new(),
            entries: Vec::new(),
        }
    }

    /// Sets the bulk OUT max packet size used for the short-packet padding.
    pub fn set_max_packet(&mut self, max_packet: u16) {
        self.max_packet = usize::from(max_packet);
    }

    /// Sets the alignment of the NDP inside the block (the device's
    /// `wNdpOutAlignment`). Powers of two from 4 to 64 are taken; anything
    /// else leaves the alignment at 4. Returns the alignment now in use.
    pub fn set_ndp_alignment(&mut self, alignment: u16) -> u16 {
        let chosen = if usable_divisor(alignment) {
            alignment
        } else {
            NDP_ALIGNMENT_DEFAULT
        };
        self.ndp_alignment = usize::from(chosen);
        chosen
    }

    /// Sets where datagrams start: at block offsets with
    /// `offset % divisor == remainder`. A power of two from 4 to 64 with a
    /// remainder below it is taken; anything else means (4, 0). Returns the
    /// pair now in use. Call it on an empty encoder.
    pub fn set_datagram_alignment(&mut self, divisor: u16, remainder: u16) -> (u16, u16) {
        let chosen = if usable_divisor(divisor) && remainder < divisor {
            (divisor, remainder)
        } else {
            (NDP_ALIGNMENT_DEFAULT, 0)
        };
        self.datagram_divisor = usize::from(chosen.0);
        self.datagram_remainder = usize::from(chosen.1);
        chosen
    }

    /// Limits the datagrams per block (the device's `wNtbOutMaxDatagrams`;
    /// 0 = no limit).
    pub fn set_max_datagrams(&mut self, max: u16) {
        self.max_datagrams = usize::from(max);
    }

    /// Start of the datagram area in a block whose NDP ends at `ndp_end`.
    fn body_base(&self, ndp_end: usize) -> usize {
        place(ndp_end, self.datagram_divisor, self.datagram_remainder)
    }

    /// Offset of the NDP: the first aligned offset after the NTH.
    fn ndp_index(&self) -> usize {
        align_up(self.format.nth_len(), self.ndp_alignment)
    }

    /// Whether a block of `total` bytes needs the one-byte short-packet pad.
    fn needs_pad(&self, total: usize) -> bool {
        self.max_packet > 0 && total.is_multiple_of(self.max_packet)
    }

    /// Size the finished block would have with one more frame of `frame_len`,
    /// including the short-packet pad when it would be needed.
    fn size_with(&self, frame_len: usize) -> usize {
        let count = self.entries.len() + 1;
        let ndp = self.format.ndp_header_len() + self.format.entry_len() * (count + 1);
        let base = self.body_base(self.ndp_index() + ndp);
        let start = align_up(self.body.len(), self.datagram_divisor);
        let raw = base + start + frame_len;
        raw + usize::from(self.needs_pad(raw))
    }

    /// Appends one frame. Returns `false` (and adds nothing) when the frame is
    /// empty, too large for one block, or would overflow the block (its size
    /// or its datagram limit).
    pub fn push(&mut self, frame: &[u8]) -> bool {
        let full = self.max_datagrams > 0 && self.entries.len() >= self.max_datagrams;
        if frame.is_empty() || full || self.size_with(frame.len()) > self.max {
            return false;
        }
        let start = align_up(self.body.len(), self.datagram_divisor);
        self.body.resize(start, 0);
        self.entries.push((start, frame.len()));
        self.body.put_slice(frame);
        true
    }

    /// `true` when no frame is queued.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Writes the NTB and resets the encoder, or `None` when empty.
    pub fn finish(&mut self) -> Option<Bytes> {
        if self.entries.is_empty() {
            return None;
        }
        let count = self.entries.len();
        let ndp_index = self.ndp_index();
        let ndp_len = self.format.ndp_header_len() + self.format.entry_len() * (count + 1);
        let base = self.body_base(ndp_index + ndp_len);
        let raw = base + self.body.len();
        let total = raw + usize::from(self.needs_pad(raw));
        let mut out = BytesMut::with_capacity(total);
        let seq = self.sequence;
        self.sequence = self.sequence.wrapping_add(1);
        match self.format {
            NtbFormat::Ntb16 => {
                out.put_u32_le(NTH16_SIG);
                out.put_u16_le(NTH16_LEN as u16);
                out.put_u16_le(seq);
                out.put_u16_le(total as u16);
                out.put_u16_le(ndp_index as u16);
                out.resize(ndp_index, 0);
                out.put_u32_le(NDP16_SIG);
                out.put_u16_le(ndp_len as u16);
                out.put_u16_le(0); // next NDP index
                for &(off, len) in &self.entries {
                    out.put_u16_le((base + off) as u16);
                    out.put_u16_le(len as u16);
                }
                out.put_u32_le(0); // terminator
            }
            NtbFormat::Ntb32 => {
                out.put_u32_le(NTH32_SIG);
                out.put_u16_le(NTH32_LEN as u16);
                out.put_u16_le(seq);
                out.put_u32_le(total as u32);
                out.put_u32_le(ndp_index as u32);
                out.resize(ndp_index, 0);
                out.put_u32_le(NDP32_SIG);
                out.put_u16_le(ndp_len as u16);
                out.put_u16_le(0); // reserved
                out.put_u32_le(0); // next NDP index
                out.put_u32_le(0); // reserved
                for &(off, len) in &self.entries {
                    out.put_u32_le((base + off) as u32);
                    out.put_u32_le(len as u32);
                }
                out.put_u32_le(0);
                out.put_u32_le(0);
            }
        }
        out.resize(base, 0);
        out.extend_from_slice(&self.body);
        // The pad byte (if any) is part of the block length written above.
        out.resize(total, 0);
        self.body.clear();
        self.entries.clear();
        Some(out.freeze())
    }
}

/// Queues the frame in `buf[..len]` and then every frame `next` has ready, up
/// to a full block. `next` reads one frame into the buffer and returns its
/// length, or `None` when no frame is waiting.
///
/// Returns the length of a frame that is left in `buf` because the block was
/// full; it belongs at the start of the next block. A first frame that does
/// not even fit an empty block is dropped (the encoder then stays empty).
pub fn fill_block<E>(
    encoder: &mut NcmEncoder,
    buf: &mut [u8],
    len: usize,
    mut next: impl FnMut(&mut [u8]) -> Result<Option<usize>, E>,
) -> Result<Option<usize>, E> {
    if !encoder.push(&buf[..len]) {
        return Ok(None);
    }
    while let Some(n) = next(buf)? {
        if n > 0 && !encoder.push(&buf[..n]) {
            return Ok(Some(n));
        }
    }
    Ok(None)
}

/// Unpacks NTBs from the car. Keeps no state besides the reusable scratch
/// needed for nothing: decoding borrows the input and yields slices.
#[derive(Debug, Default)]
pub struct NcmDecoder {
    /// Blocks decoded so far (diagnostics).
    pub blocks: u64,
    /// Datagrams skipped because their index or length was invalid.
    pub bad_entries: u64,
}

impl NcmDecoder {
    /// A decoder with zeroed counters.
    pub fn new() -> Self {
        Self::default()
    }

    /// Decodes one NTB, calling `out` with every datagram in order. Returns the
    /// number of datagrams delivered. Zero-length datagrams are skipped.
    pub fn decode(&mut self, ntb: &[u8], out: &mut impl FnMut(&[u8])) -> Result<usize, NcmError> {
        if ntb.len() < 4 {
            return Err(NcmError::TooShort);
        }
        let sig = u32::from_le_bytes([ntb[0], ntb[1], ntb[2], ntb[3]]);
        let format = match sig {
            NTH16_SIG => NtbFormat::Ntb16,
            NTH32_SIG => NtbFormat::Ntb32,
            _ => return Err(NcmError::BadNthSignature),
        };
        let nth = format.nth_len();
        if ntb.len() < nth {
            return Err(NcmError::TooShort);
        }
        let (declared_len, ndp_index) = match format {
            NtbFormat::Ntb16 => (u16_at(ntb, 8)? as usize, u16_at(ntb, 10)? as usize),
            NtbFormat::Ntb32 => (u32_at(ntb, 8)? as usize, u32_at(ntb, 12)? as usize),
        };
        // NCM 1.0 lets a zero block length mean "the block ends with the short
        // packet": the whole transfer is the block.
        let block_len = if declared_len == 0 {
            ntb.len()
        } else {
            declared_len
        };
        if block_len > ntb.len() || block_len < nth {
            return Err(NcmError::BadBlockLength);
        }
        let block = &ntb[..block_len];
        self.blocks += 1;

        let mut delivered = 0usize;
        let mut index = ndp_index;
        for _ in 0..MAX_NDP_CHAIN {
            if index == 0 {
                return Ok(delivered);
            }
            let (next, n) = self.walk_ndp(block, index, format, out)?;
            delivered += n;
            index = next;
        }
        Err(NcmError::NdpChain)
    }

    /// Walks one NDP at `index`, returns the next NDP index and the number of
    /// datagrams delivered.
    fn walk_ndp(
        &mut self,
        block: &[u8],
        index: usize,
        format: NtbFormat,
        out: &mut impl FnMut(&[u8]),
    ) -> Result<(usize, usize), NcmError> {
        if !index.is_multiple_of(4) || index + format.ndp_header_len() > block.len() {
            return Err(NcmError::OutOfRange);
        }
        let sig = u32_at(block, index)?;
        let ok_sig = match format {
            NtbFormat::Ntb16 => sig == NDP16_SIG || sig == NDP16_SIG_CRC,
            NtbFormat::Ntb32 => sig == NDP32_SIG || sig == NDP32_SIG_CRC,
        };
        if !ok_sig {
            return Err(NcmError::BadNdpSignature);
        }
        let (ndp_len, next) = match format {
            NtbFormat::Ntb16 => (
                u16_at(block, index + 4)? as usize,
                u16_at(block, index + 6)? as usize,
            ),
            NtbFormat::Ntb32 => (
                u16_at(block, index + 4)? as usize,
                u32_at(block, index + 8)? as usize,
            ),
        };
        let header = format.ndp_header_len();
        if ndp_len < header || index + ndp_len > block.len() {
            return Err(NcmError::OutOfRange);
        }
        let mut delivered = 0usize;
        let mut pos = index + header;
        let end = index + ndp_len;
        while pos + format.entry_len() <= end {
            let (dgram_index, dgram_len) = match format {
                NtbFormat::Ntb16 => (
                    u16_at(block, pos)? as usize,
                    u16_at(block, pos + 2)? as usize,
                ),
                NtbFormat::Ntb32 => (
                    u32_at(block, pos)? as usize,
                    u32_at(block, pos + 4)? as usize,
                ),
            };
            pos += format.entry_len();
            if dgram_index == 0 && dgram_len == 0 {
                break; // terminator
            }
            let fits = dgram_index
                .checked_add(dgram_len)
                .is_some_and(|stop| stop <= block.len());
            if !fits {
                self.bad_entries += 1;
                return Err(NcmError::OutOfRange);
            }
            if dgram_len > 0 {
                out(&block[dgram_index..dgram_index + dgram_len]);
                delivered += 1;
            }
        }
        Ok((next, delivered))
    }
}

/// The device's NTB limits, from the class request `GET_NTB_PARAMETERS`
/// (NCM 1.0 table 6-3, 28 bytes). Logged on first contact.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NtbParameters {
    /// `bmNtbFormatsSupported` (bit 0: NTB-16, bit 1: NTB-32).
    pub formats: u16,
    /// `dwNtbInMaxSize`: largest NTB the device sends.
    pub in_max_size: u32,
    /// `dwNtbOutMaxSize`: largest NTB the device accepts (0 = no limit given).
    pub out_max_size: u32,
    /// `wNdpInAlignment` of the device's NTBs.
    pub in_alignment: u16,
    /// `wNdpOutDivisor`: modulus of the payload alignment of datagrams we send.
    pub out_divisor: u16,
    /// `wNdpOutPayloadRemainder`: remainder of that alignment.
    pub out_payload_remainder: u16,
    /// `wNdpOutAlignment` the device requires.
    pub out_alignment: u16,
    /// `wNtbOutMaxDatagrams` (0 = no limit given).
    pub out_max_datagrams: u16,
}

impl NtbParameters {
    /// Parses the 28-byte reply. Returns `None` when the reply is too short;
    /// the length field itself is not trusted beyond that.
    pub fn parse(reply: &[u8]) -> Option<Self> {
        if reply.len() < 28 {
            return None;
        }
        let u16le = |at: usize| u16::from_le_bytes([reply[at], reply[at + 1]]);
        let u32le = |at: usize| {
            u32::from_le_bytes([reply[at], reply[at + 1], reply[at + 2], reply[at + 3]])
        };
        Some(Self {
            formats: u16le(2),
            in_max_size: u32le(4),
            in_alignment: u16le(12),
            out_max_size: u32le(16),
            out_divisor: u16le(20),
            out_payload_remainder: u16le(22),
            out_alignment: u16le(24),
            out_max_datagrams: u16le(26),
        })
    }

    /// The (divisor, remainder) for [`NcmEncoder::set_datagram_alignment`].
    ///
    /// NCM 1.0 aligns the *payload* of the frame, which starts after the
    /// 14-byte Ethernet header, so the start of the datagram is that much
    /// earlier. The Linux `cdc_ncm` driver computes the same (it sends to a
    /// device with divisor 4 and remainder 0 at offsets of 2 modulo 4). An
    /// unusable divisor is returned as it is, for the encoder to refuse.
    pub fn datagram_alignment(&self) -> (u16, u16) {
        let divisor = self.out_divisor;
        if !usable_divisor(divisor) {
            return (divisor, self.out_payload_remainder);
        }
        let remainder = if self.out_payload_remainder < divisor {
            self.out_payload_remainder
        } else {
            0
        };
        (
            divisor,
            remainder.wrapping_sub(ETHERNET_HEADER_LEN) & (divisor - 1),
        )
    }

    /// Most datagrams to put in one block for this device.
    pub fn datagram_limit(&self) -> u16 {
        match self.out_max_datagrams {
            0 => MAX_DATAGRAMS,
            n => n.min(MAX_DATAGRAMS),
        }
    }
}

/// Smallest NTB size NCM 1.0 allows a device to declare.
pub const NTB_MIN_SIZE: u32 = 2_048;
/// Largest bulk IN buffer the bridge allocates when the device's NTB size
/// could not be limited (also the value assumed when the device gave none).
pub const RX_BUFFER_FALLBACK_MAX: u32 = 65_536;

/// Rounds `n` up to a multiple of `unit` (`unit` is at least 1).
pub fn round_up(n: usize, unit: usize) -> usize {
    let unit = unit.max(1);
    n.div_ceil(unit) * unit
}

/// The NTB size asked for with `SET_NTB_INPUT_SIZE`: the configured cap,
/// lowered to the device's `dwNtbInMaxSize` when it gave one.
pub fn rx_target(configured: u32, params: Option<NtbParameters>) -> u32 {
    match params {
        Some(p) if p.in_max_size > 0 => configured.min(p.in_max_size),
        _ => configured,
    }
}

/// The bulk IN transfer size of the NCM bridge, in whole packets of `mps`.
///
/// * `input_size_set` (the device took `SET_NTB_INPUT_SIZE`): the negotiated
///   size, [`rx_target`].
/// * Otherwise the device keeps sending blocks of up to its own
///   `dwNtbInMaxSize`, so the buffer must hold that: the declared size when
///   `GET_NTB_PARAMETERS` gave one, else [`RX_BUFFER_FALLBACK_MAX`], clamped
///   to [`NTB_MIN_SIZE`]..=[`RX_BUFFER_FALLBACK_MAX`]. A smaller buffer would
///   fail every larger transfer with `EOVERFLOW`.
pub fn rx_buffer_size(
    configured: u32,
    params: Option<NtbParameters>,
    input_size_set: bool,
    mps: usize,
) -> usize {
    let bytes = if input_size_set {
        rx_target(configured, params)
    } else {
        params
            .map(|p| p.in_max_size)
            .filter(|&v| v > 0)
            .unwrap_or(RX_BUFFER_FALLBACK_MAX)
            .clamp(NTB_MIN_SIZE, RX_BUFFER_FALLBACK_MAX)
    };
    round_up(bytes as usize, mps)
}

fn u16_at(b: &[u8], at: usize) -> Result<u16, NcmError> {
    b.get(at..at + 2)
        .map(|s| u16::from_le_bytes([s[0], s[1]]))
        .ok_or(NcmError::TooShort)
}

fn u32_at(b: &[u8], at: usize) -> Result<u32, NcmError> {
    b.get(at..at + 4)
        .map(|s| u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
        .ok_or(NcmError::TooShort)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn collect(dec: &mut NcmDecoder, ntb: &[u8]) -> Result<Vec<Vec<u8>>, NcmError> {
        let mut v = Vec::new();
        dec.decode(ntb, &mut |f| v.push(f.to_vec()))?;
        Ok(v)
    }

    #[test]
    fn ntb16_round_trip_two_frames() {
        let mut enc = NcmEncoder::new(NtbFormat::Ntb16, 2048);
        assert!(enc.push(&[1, 2, 3, 4, 5]));
        assert!(enc.push(&[9; 60]));
        let ntb = enc.finish().unwrap();
        assert!(enc.is_empty());
        assert_eq!(u32::from_le_bytes(ntb[0..4].try_into().unwrap()), NTH16_SIG);
        assert_eq!(u16::from_le_bytes([ntb[8], ntb[9]]) as usize, ntb.len());
        let mut dec = NcmDecoder::new();
        let frames = collect(&mut dec, &ntb).unwrap();
        assert_eq!(frames, vec![vec![1, 2, 3, 4, 5], vec![9; 60]]);
        assert_eq!(dec.blocks, 1);
    }

    #[test]
    fn ntb32_round_trip() {
        let mut enc = NcmEncoder::new(NtbFormat::Ntb32, 100_000);
        for n in 1..=5u8 {
            assert!(enc.push(&vec![n; 20 * n as usize]));
        }
        let ntb = enc.finish().unwrap();
        assert_eq!(u32::from_le_bytes(ntb[0..4].try_into().unwrap()), NTH32_SIG);
        let frames = collect(&mut NcmDecoder::new(), &ntb).unwrap();
        assert_eq!(frames.len(), 5);
        assert_eq!(frames[4], vec![5u8; 100]);
    }

    #[test]
    fn datagrams_start_on_four_byte_boundaries() {
        let mut enc = NcmEncoder::new(NtbFormat::Ntb16, 4096);
        enc.push(&[1; 3]);
        enc.push(&[2; 5]);
        let ntb = enc.finish().unwrap();
        // First NDP entry is at 12 + 8 = 20; its index must be aligned.
        let idx0 = u16::from_le_bytes([ntb[20], ntb[21]]) as usize;
        let idx1 = u16::from_le_bytes([ntb[24], ntb[25]]) as usize;
        assert_eq!(idx0 % 4, 0);
        assert_eq!(idx1 % 4, 0);
        assert!(idx1 > idx0);
    }

    #[test]
    fn push_refuses_when_block_would_overflow() {
        let mut enc = NcmEncoder::new(NtbFormat::Ntb16, 64);
        assert!(enc.push(&[0; 20]));
        assert!(!enc.push(&[0; 40]));
        assert!(enc.push(&[0; 8]));
        assert!(!enc.push(&[]));
        let ntb = enc.finish().unwrap();
        assert!(ntb.len() <= 64);
        assert!(enc.finish().is_none());
    }

    #[test]
    fn encoder_sequence_increments() {
        let mut enc = NcmEncoder::new(NtbFormat::Ntb16, 512);
        enc.push(&[1; 4]);
        let a = enc.finish().unwrap();
        enc.push(&[1; 4]);
        let b = enc.finish().unwrap();
        assert_eq!(u16::from_le_bytes([a[6], a[7]]), 0);
        assert_eq!(u16::from_le_bytes([b[6], b[7]]), 1);
    }

    #[test]
    fn decoder_rejects_short_and_bad_signatures() {
        let mut dec = NcmDecoder::new();
        assert_eq!(collect(&mut dec, &[0; 3]), Err(NcmError::TooShort));
        assert_eq!(collect(&mut dec, &[0; 16]), Err(NcmError::BadNthSignature));
    }

    #[test]
    fn decoder_rejects_truncated_block() {
        let mut enc = NcmEncoder::new(NtbFormat::Ntb16, 512);
        enc.push(&[7; 30]);
        let ntb = enc.finish().unwrap();
        // Block length field larger than the buffer.
        assert_eq!(
            collect(&mut NcmDecoder::new(), &ntb[..ntb.len() - 10]),
            Err(NcmError::BadBlockLength)
        );
    }

    #[test]
    fn decoder_rejects_datagram_outside_block() {
        let mut enc = NcmEncoder::new(NtbFormat::Ntb16, 512);
        enc.push(&[7; 30]);
        let mut ntb = enc.finish().unwrap().to_vec();
        // Corrupt the datagram length of entry 0 (offset 22..24).
        ntb[22] = 0xFF;
        ntb[23] = 0x7F;
        assert_eq!(
            collect(&mut NcmDecoder::new(), &ntb),
            Err(NcmError::OutOfRange)
        );
    }

    #[test]
    fn decoder_rejects_cyclic_ndp_chain() {
        let mut enc = NcmEncoder::new(NtbFormat::Ntb16, 512);
        enc.push(&[7; 8]);
        let mut ntb = enc.finish().unwrap().to_vec();
        // Make the NDP point at itself (next index field at NDP offset 6).
        ntb[18] = 12;
        ntb[19] = 0;
        assert_eq!(
            collect(&mut NcmDecoder::new(), &ntb),
            Err(NcmError::NdpChain)
        );
    }

    #[test]
    fn decoder_rejects_bad_ndp_signature() {
        let mut enc = NcmEncoder::new(NtbFormat::Ntb16, 512);
        enc.push(&[7; 8]);
        let mut ntb = enc.finish().unwrap().to_vec();
        ntb[12] = b'X';
        assert_eq!(
            collect(&mut NcmDecoder::new(), &ntb),
            Err(NcmError::BadNdpSignature)
        );
    }

    #[test]
    fn decoder_skips_zero_length_entries_and_counts_nothing_else() {
        let mut enc = NcmEncoder::new(NtbFormat::Ntb32, 512);
        enc.push(&[5; 12]);
        let mut ntb = enc.finish().unwrap().to_vec();
        // Entry 0 is at NDP32 offset 16 = 32; set its length to zero.
        ntb[36..40].copy_from_slice(&0u32.to_le_bytes());
        let frames = collect(&mut NcmDecoder::new(), &ntb).unwrap();
        assert!(frames.is_empty());
    }

    #[test]
    fn decoder_accepts_crc_signature_variant() {
        let mut enc = NcmEncoder::new(NtbFormat::Ntb16, 512);
        enc.push(&[3; 8]);
        let mut ntb = enc.finish().unwrap().to_vec();
        ntb[12..16].copy_from_slice(&NDP16_SIG_CRC.to_le_bytes());
        assert_eq!(
            collect(&mut NcmDecoder::new(), &ntb).unwrap(),
            vec![vec![3; 8]]
        );
    }

    #[test]
    fn random_garbage_never_panics() {
        let mut seed: u32 = 0x1234_5678;
        let mut dec = NcmDecoder::new();
        for round in 0..2000 {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
            let len = (seed as usize % 80) + 1;
            let mut buf: Vec<u8> = (0..len).map(|i| (seed >> (i % 24)) as u8).collect();
            if round % 2 == 0 && buf.len() >= 4 {
                buf[..4].copy_from_slice(&NTH16_SIG.to_le_bytes());
            }
            let _ = collect(&mut dec, &buf);
        }
    }

    #[test]
    fn block_on_a_max_packet_multiple_gets_a_pad_byte() {
        // NTH16 (12) + NDP16 (8 + 4 * 2) = 28 bytes; 28 + 484 = 512 = max packet.
        let mut enc = NcmEncoder::new(NtbFormat::Ntb16, 4096);
        enc.set_max_packet(512);
        assert!(enc.push(&[0x5A; 484]));
        let ntb = enc.finish().unwrap();
        assert_eq!(ntb.len(), 513);
        assert_eq!(u16::from_le_bytes([ntb[8], ntb[9]]), 513);
        let frames = collect(&mut NcmDecoder::new(), &ntb).unwrap();
        assert_eq!(frames, vec![vec![0x5A; 484]]);
    }

    #[test]
    fn block_below_the_max_packet_multiple_is_not_padded() {
        let mut enc = NcmEncoder::new(NtbFormat::Ntb16, 4096);
        enc.set_max_packet(512);
        assert!(enc.push(&[0x5A; 483]));
        let ntb = enc.finish().unwrap();
        assert_eq!(ntb.len(), 511);
        assert_eq!(u16::from_le_bytes([ntb[8], ntb[9]]), 511);
    }

    #[test]
    fn padding_is_reserved_when_checking_the_block_limit() {
        // The 484-byte frame would finish at exactly 512 with max packet 512,
        // so a 512-byte cap must refuse it (the pad would make 513).
        let mut enc = NcmEncoder::new(NtbFormat::Ntb16, 512);
        enc.set_max_packet(512);
        assert!(!enc.push(&[0; 484]));
        assert!(enc.push(&[0; 483]));
        assert!(enc.finish().unwrap().len() <= 512);
    }

    #[test]
    fn ndp_alignment_of_eight_moves_the_ndp_to_sixteen() {
        let mut enc = NcmEncoder::new(NtbFormat::Ntb16, 2048);
        assert_eq!(enc.set_ndp_alignment(8), 8);
        assert!(enc.push(&[0xA5; 61]));
        assert!(enc.push(&[0x3C; 7]));
        let ntb = enc.finish().unwrap();
        // NTH-16 is 12 bytes; the next multiple of 8 is 16.
        assert_eq!(u16::from_le_bytes([ntb[10], ntb[11]]), 16);
        assert_eq!(ntb[12..16], [0; 4]);
        assert_eq!(
            u32::from_le_bytes(ntb[16..20].try_into().unwrap()),
            NDP16_SIG
        );
        assert_eq!(u16::from_le_bytes([ntb[8], ntb[9]]) as usize, ntb.len());
        // First datagram: after the NDP (8 + 4 * 3 = 20 bytes at 16), aligned.
        assert_eq!(u16::from_le_bytes([ntb[24], ntb[25]]), 36);
        let frames = collect(&mut NcmDecoder::new(), &ntb).unwrap();
        assert_eq!(frames, vec![vec![0xA5; 61], vec![0x3C; 7]]);
    }

    #[test]
    fn ndp_alignment_is_counted_in_the_block_limit() {
        // Alignment 4: 12 + 16 + 36 = 64 fits. Alignment 8: 16 + 16 + 36 = 68 does not.
        let mut enc = NcmEncoder::new(NtbFormat::Ntb16, 64);
        assert!(enc.push(&[1; 36]));
        assert_eq!(enc.finish().unwrap().len(), 64);
        enc.set_ndp_alignment(8);
        assert!(!enc.push(&[1; 36]));
        assert!(enc.push(&[1; 32]));
        assert_eq!(enc.finish().unwrap().len(), 64);
    }

    #[test]
    fn unusable_ndp_alignments_fall_back_to_four() {
        let mut enc = NcmEncoder::new(NtbFormat::Ntb16, 512);
        for bad in [0u16, 1, 2, 6, 12, 128, 0xFFFF] {
            assert_eq!(enc.set_ndp_alignment(bad), 4);
        }
        for good in [4u16, 8, 16, 32, 64] {
            assert_eq!(enc.set_ndp_alignment(good), good);
        }
        enc.set_ndp_alignment(3);
        enc.push(&[7; 10]);
        let ntb = enc.finish().unwrap();
        assert_eq!(u16::from_le_bytes([ntb[10], ntb[11]]), 12);
    }

    #[test]
    fn ntb32_honours_the_ndp_alignment() {
        let mut enc = NcmEncoder::new(NtbFormat::Ntb32, 100_000);
        enc.set_ndp_alignment(32);
        assert!(enc.push(&[9; 33]));
        let ntb = enc.finish().unwrap();
        assert_eq!(u32::from_le_bytes(ntb[12..16].try_into().unwrap()), 32);
        assert_eq!(
            collect(&mut NcmDecoder::new(), &ntb).unwrap(),
            vec![vec![9; 33]]
        );
    }

    #[test]
    fn zero_block_length_means_the_whole_transfer() {
        let mut enc = NcmEncoder::new(NtbFormat::Ntb16, 512);
        enc.push(&[4; 20]);
        enc.push(&[6; 9]);
        let mut ntb = enc.finish().unwrap().to_vec();
        let expected = collect(&mut NcmDecoder::new(), &ntb).unwrap();
        ntb[8..10].copy_from_slice(&0u16.to_le_bytes());
        assert_eq!(collect(&mut NcmDecoder::new(), &ntb).unwrap(), expected);
        assert_eq!(expected.len(), 2);
    }

    #[test]
    fn ntb_parameters_parse_the_28_byte_reply() {
        let mut r = [0u8; 28];
        r[0..2].copy_from_slice(&28u16.to_le_bytes());
        r[2..4].copy_from_slice(&0x0003u16.to_le_bytes());
        r[4..8].copy_from_slice(&16_384u32.to_le_bytes());
        r[12..14].copy_from_slice(&4u16.to_le_bytes());
        r[16..20].copy_from_slice(&15_224u32.to_le_bytes());
        r[20..22].copy_from_slice(&8u16.to_le_bytes());
        r[22..24].copy_from_slice(&6u16.to_le_bytes());
        r[24..26].copy_from_slice(&4u16.to_le_bytes());
        r[26..28].copy_from_slice(&40u16.to_le_bytes());
        let p = NtbParameters::parse(&r).unwrap();
        assert_eq!(p.formats, 3);
        assert_eq!(p.in_max_size, 16_384);
        assert_eq!(p.in_alignment, 4);
        assert_eq!(p.out_max_size, 15_224);
        assert_eq!((p.out_divisor, p.out_payload_remainder), (8, 6));
        assert_eq!(p.out_alignment, 4);
        assert_eq!(p.out_max_datagrams, 40);
        assert_eq!(NtbParameters::parse(&r[..27]), None);
    }

    fn params_with_in_max(in_max_size: u32) -> NtbParameters {
        NtbParameters {
            formats: 1,
            in_max_size,
            out_max_size: 15_224,
            in_alignment: 4,
            out_divisor: 4,
            out_payload_remainder: 0,
            out_alignment: 4,
            out_max_datagrams: 0,
        }
    }

    /// The datagram offsets in the NDP of an NTB-16 block.
    fn offsets16(ntb: &[u8]) -> Vec<usize> {
        let ndp = u16_at(ntb, 10).unwrap() as usize;
        let len = u16_at(ntb, ndp + 4).unwrap() as usize;
        (ndp + 8..ndp + len - 4)
            .step_by(4)
            .map(|p| u16_at(ntb, p).unwrap() as usize)
            .collect()
    }

    #[test]
    fn datagram_alignment_round_trips() {
        let frames = vec![vec![1u8; 61], vec![2; 7], vec![3; 100], vec![4; 1]];
        for (divisor, remainder) in [(4u16, 0u16), (8, 0), (4, 2), (64, 50)] {
            let mut enc = NcmEncoder::new(NtbFormat::Ntb16, 4096);
            enc.set_max_packet(512);
            assert_eq!(
                enc.set_datagram_alignment(divisor, remainder),
                (divisor, remainder)
            );
            for f in &frames {
                assert!(enc.push(f));
            }
            let ntb = enc.finish().unwrap();
            for off in offsets16(&ntb) {
                assert_eq!(off % divisor as usize, remainder as usize);
            }
            // The first datagram takes the first such offset after the NDP (12 + 28).
            let first = (40..)
                .find(|o| o % divisor as usize == remainder as usize)
                .unwrap();
            assert_eq!(offsets16(&ntb)[0], first);
            assert_eq!(collect(&mut NcmDecoder::new(), &ntb).unwrap(), frames);
        }
    }

    #[test]
    fn datagram_alignment_is_counted_in_the_block_limit() {
        // NTH 12 + NDP 16 = 28; remainder 2 moves the datagram to 30.
        let mut enc = NcmEncoder::new(NtbFormat::Ntb16, 64);
        enc.set_datagram_alignment(4, 2);
        assert!(!enc.push(&[1; 35]));
        assert!(enc.push(&[1; 34]));
        assert_eq!(enc.finish().unwrap().len(), 64);
    }

    #[test]
    fn unusable_datagram_alignments_fall_back() {
        let mut enc = NcmEncoder::new(NtbFormat::Ntb16, 512);
        for (d, r) in [(0, 0), (2, 0), (12, 0), (128, 0), (8, 8), (4, 9)] {
            assert_eq!(enc.set_datagram_alignment(d, r), (4, 0));
        }
    }

    #[test]
    fn payload_remainder_is_converted_to_the_datagram_start() {
        let mut p = params_with_in_max(16_384);
        for (d, r) in [(4u16, 0u16), (4, 2), (8, 0), (32, 5)] {
            (p.out_divisor, p.out_payload_remainder) = (d, r);
            let (divisor, start) = p.datagram_alignment();
            assert_eq!(divisor, d);
            assert!(start < d);
            assert_eq!((start + 14) % d, r);
        }
        // A remainder outside the divisor counts as 0; a bad divisor is passed on.
        (p.out_divisor, p.out_payload_remainder) = (4, 7);
        assert_eq!(p.datagram_alignment(), (4, 2));
        (p.out_divisor, p.out_payload_remainder) = (0, 0);
        assert_eq!(p.datagram_alignment(), (0, 0));
    }

    #[test]
    fn datagram_limit_is_the_devices_up_to_ours() {
        let mut p = params_with_in_max(16_384);
        assert_eq!(p.datagram_limit(), MAX_DATAGRAMS);
        p.out_max_datagrams = 3;
        assert_eq!(p.datagram_limit(), 3);
        p.out_max_datagrams = 1_000;
        assert_eq!(p.datagram_limit(), MAX_DATAGRAMS);
    }

    /// Runs the transmit loop of the bridge over `frames` and returns the blocks.
    fn batches(enc: &mut NcmEncoder, frames: &[Vec<u8>]) -> Vec<Bytes> {
        let mut queue = frames.iter();
        let mut take = |buf: &mut [u8]| {
            queue.next().map(|f| {
                buf[..f.len()].copy_from_slice(f);
                f.len()
            })
        };
        let mut buf = [0u8; 2048];
        let mut blocks = Vec::new();
        let mut carried: Option<usize> = None;
        while let Some(n) = carried.take().or_else(|| take(&mut buf)) {
            carried = fill_block(enc, &mut buf, n, |b| Ok::<_, NcmError>(take(b))).unwrap();
            blocks.extend(enc.finish());
        }
        blocks
    }

    #[test]
    fn waiting_frames_share_a_block_and_none_is_lost() {
        let frames: Vec<Vec<u8>> = (1..=9u8).map(|n| vec![n; 1_000]).collect();
        let mut enc = NcmEncoder::new(NtbFormat::Ntb16, 4_200);
        let blocks = batches(&mut enc, &frames);
        assert_eq!(blocks.len(), 3, "4 + 4 + 1 frames");
        let mut got = Vec::new();
        for b in &blocks {
            assert!(b.len() <= 4_200);
            got.extend(collect(&mut NcmDecoder::new(), b).unwrap());
        }
        assert_eq!(got, frames);
    }

    #[test]
    fn a_batch_respects_the_datagram_limit() {
        let frames: Vec<Vec<u8>> = (1..=5u8).map(|n| vec![n; 60]).collect();
        let mut enc = NcmEncoder::new(NtbFormat::Ntb16, 4_096);
        enc.set_max_datagrams(2);
        let blocks = batches(&mut enc, &frames);
        let sizes: Vec<usize> = blocks.iter().map(|b| offsets16(b).len()).collect();
        assert_eq!(sizes, [2, 2, 1]);
    }

    #[test]
    fn a_frame_too_large_for_any_block_is_dropped_alone() {
        let frames = vec![vec![1u8; 60], vec![2; 1_500], vec![3; 60]];
        let mut enc = NcmEncoder::new(NtbFormat::Ntb16, 512);
        let mut got = Vec::new();
        for b in batches(&mut enc, &frames) {
            got.extend(collect(&mut NcmDecoder::new(), &b).unwrap());
        }
        assert_eq!(got, vec![vec![1u8; 60], vec![3; 60]]);
    }

    #[test]
    fn rx_buffer_is_the_negotiated_size_when_the_car_took_it() {
        // The car declared 16384 and accepted our 12288.
        let p = Some(params_with_in_max(16_384));
        assert_eq!(rx_buffer_size(12_288, p, true, 512), 12_288);
        // The car's own limit is lower than the configured cap.
        let small = Some(params_with_in_max(8_192));
        assert_eq!(rx_buffer_size(12_288, small, true, 512), 8_192);
        // No parameters, but the size was accepted: the configured cap, in whole packets.
        assert_eq!(rx_buffer_size(12_300, None, true, 512), 12_800);
    }

    #[test]
    fn rx_buffer_holds_the_cars_own_size_when_it_refused_ours() {
        // SET_NTB_INPUT_SIZE refused: the car keeps sending up to 16384.
        let p = Some(params_with_in_max(16_384));
        assert_eq!(rx_buffer_size(12_288, p, false, 512), 16_384);
        let odd = Some(params_with_in_max(16_000));
        assert_eq!(rx_buffer_size(12_288, odd, false, 512), 16_384);
        // A car below the configured cap needs no more than it sends.
        let small = Some(params_with_in_max(4_096));
        assert_eq!(rx_buffer_size(12_288, small, false, 512), 4_096);
    }

    #[test]
    fn rx_buffer_is_64k_when_nothing_is_known() {
        // Both requests failed, or the car declared a size of zero.
        assert_eq!(rx_buffer_size(12_288, None, false, 512), 65_536);
        let zero = Some(params_with_in_max(0));
        assert_eq!(rx_buffer_size(12_288, zero, false, 512), 65_536);
        assert_eq!(rx_buffer_size(12_288, None, false, 0), 65_536);
    }

    #[test]
    fn rx_buffer_is_clamped_when_the_car_refused_and_declares_extremes() {
        let huge = Some(params_with_in_max(1_048_576));
        assert_eq!(rx_buffer_size(12_288, huge, false, 512), 65_536);
        let tiny = Some(params_with_in_max(512));
        assert_eq!(rx_buffer_size(12_288, tiny, false, 512), 2_048);
        // Super-speed packets: still whole packets.
        assert_eq!(rx_buffer_size(12_288, tiny, false, 1_024), 2_048);
    }

    #[test]
    fn rx_target_takes_the_smaller_of_cap_and_device_limit() {
        assert_eq!(rx_target(12_288, None), 12_288);
        assert_eq!(rx_target(12_288, Some(params_with_in_max(0))), 12_288);
        assert_eq!(rx_target(12_288, Some(params_with_in_max(16_384))), 12_288);
        assert_eq!(rx_target(12_288, Some(params_with_in_max(4_096))), 4_096);
    }

    #[test]
    fn buffers_round_up_to_whole_packets() {
        assert_eq!(round_up(12_288, 512), 12_288);
        assert_eq!(round_up(12_300, 512), 12_288 + 512);
        assert_eq!(round_up(5, 0), 5);
    }

    #[test]
    fn format_selection() {
        assert_eq!(NtbFormat::for_max(12_288), NtbFormat::Ntb16);
        assert_eq!(NtbFormat::for_max(200_000), NtbFormat::Ntb32);
    }
}
