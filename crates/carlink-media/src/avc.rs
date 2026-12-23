//! H.264 bitstream helpers: Annex-B NAL splitting, SPS/PPS extraction, conversion to
//! the length-prefixed form of the screen stream (spec 03 section 8.1) and building the
//! `avcC` record. Pure functions, no allocation except where a `Vec` is the result.

use bytes::Bytes;

use crate::error::MediaError;

/// `nal_unit_type` of a coded slice of an IDR picture.
pub const NAL_IDR: u8 = 5;
/// `nal_unit_type` of a sequence parameter set.
pub const NAL_SPS: u8 = 7;
/// `nal_unit_type` of a picture parameter set.
pub const NAL_PPS: u8 = 8;
/// `nal_unit_type` of an access unit delimiter (dropped on the wire).
pub const NAL_AUD: u8 = 9;

/// The `nal_unit_type` of a NAL unit (header byte without its start code).
pub fn nal_type(nal: &[u8]) -> Option<u8> {
    nal.first().map(|b| b & 0x1f)
}

/// Finds the next `00 00 01` start code at or after `from`. Returns the index of the
/// first of its three bytes and the index of the payload that follows it.
fn find_start_code(data: &[u8], from: usize) -> Option<(usize, usize)> {
    let mut i = from;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            return Some((i, i + 3));
        }
        i += 1;
    }
    None
}

/// Iterator over the NAL units of an Annex-B byte stream. Each item is the NAL unit
/// without its start code and without the zero bytes that precede the next start code.
/// Empty units are skipped.
#[derive(Debug)]
pub struct NalUnits<'a> {
    data: &'a [u8],
    cursor: usize,
}

/// Splits an Annex-B stream into NAL units.
pub const fn nal_units(data: &[u8]) -> NalUnits<'_> {
    NalUnits { data, cursor: 0 }
}

impl<'a> Iterator for NalUnits<'a> {
    type Item = &'a [u8];

    fn next(&mut self) -> Option<&'a [u8]> {
        loop {
            let (_, start) = find_start_code(self.data, self.cursor)?;
            let end = find_start_code(self.data, start).map_or(self.data.len(), |(sc, _)| sc);
            self.cursor = end;
            let mut stop = end;
            while stop > start && self.data[stop - 1] == 0 {
                stop -= 1;
            }
            if stop > start {
                return Some(&self.data[start..stop]);
            }
        }
    }
}

/// `true` when the access unit contains an IDR slice.
pub fn contains_idr(annexb: &[u8]) -> bool {
    nal_units(annexb).any(|nal| nal_type(nal) == Some(NAL_IDR))
}

/// The first SPS and the first PPS of an access unit, as raw NAL units (header byte
/// included, no start code). `None` unless both are present.
pub fn extract_parameter_sets(annexb: &[u8]) -> Option<(Bytes, Bytes)> {
    let mut sps = None;
    let mut pps = None;
    for nal in nal_units(annexb) {
        match nal_type(nal) {
            Some(NAL_SPS) if sps.is_none() => sps = Some(nal),
            Some(NAL_PPS) if pps.is_none() => pps = Some(nal),
            _ => {}
        }
        if sps.is_some() && pps.is_some() {
            break;
        }
    }
    Some((Bytes::copy_from_slice(sps?), Bytes::copy_from_slice(pps?)))
}

/// Appends the access unit to `out` in the wire form of spec 03 section 8.1: every NAL
/// unit prefixed with its 32-bit big-endian length. Access unit delimiters are dropped.
pub fn annexb_to_length_prefixed(annexb: &[u8], out: &mut Vec<u8>) {
    for nal in nal_units(annexb) {
        if nal_type(nal) == Some(NAL_AUD) {
            continue;
        }
        let len = u32::try_from(nal.len()).unwrap_or(u32::MAX);
        out.extend_from_slice(&len.to_be_bytes());
        out.extend_from_slice(nal);
    }
}

/// Builds the body of an `avcC` record (ISO/IEC 14496-15) from one SPS and one PPS
/// given as raw NAL units. The NAL length size is 4, as the screen stream requires.
pub fn avc_decoder_config(sps: &[u8], pps: &[u8]) -> Result<Vec<u8>, MediaError> {
    if sps.len() < 4 || nal_type(sps) != Some(NAL_SPS) {
        return Err(MediaError::Encoder(
            "avcC needs an SPS of at least four bytes".into(),
        ));
    }
    if pps.is_empty() || nal_type(pps) != Some(NAL_PPS) {
        return Err(MediaError::Encoder("avcC needs a PPS".into()));
    }
    let sps_len = u16::try_from(sps.len())
        .map_err(|_| MediaError::Encoder("SPS longer than 65535 bytes".into()))?;
    let pps_len = u16::try_from(pps.len())
        .map_err(|_| MediaError::Encoder("PPS longer than 65535 bytes".into()))?;
    let mut out = Vec::with_capacity(11 + sps.len() + pps.len());
    out.push(1); // configurationVersion
    out.extend_from_slice(&sps[1..4]); // profile_idc, constraint flags, level_idc
    out.push(0xff); // reserved bits + lengthSizeMinusOne = 3
    out.push(0xe1); // reserved bits + one SPS
    out.extend_from_slice(&sps_len.to_be_bytes());
    out.extend_from_slice(sps);
    out.push(1); // one PPS
    out.extend_from_slice(&pps_len.to_be_bytes());
    out.extend_from_slice(pps);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SPS: &[u8] = &[0x67, 0x42, 0xc0, 0x1f, 0xaa];
    const PPS: &[u8] = &[0x68, 0xce, 0x3c, 0x80];

    fn stream(parts: &[(&[u8], bool)]) -> Vec<u8> {
        let mut v = Vec::new();
        for (nal, four) in parts {
            if *four {
                v.push(0);
            }
            v.extend_from_slice(&[0, 0, 1]);
            v.extend_from_slice(nal);
        }
        v
    }

    #[test]
    fn splits_three_and_four_byte_start_codes() {
        let data = stream(&[(SPS, true), (PPS, false), (&[0x65, 1, 2], true)]);
        let nals: Vec<&[u8]> = nal_units(&data).collect();
        assert_eq!(nals, vec![SPS, PPS, &[0x65, 1, 2][..]]);
    }

    #[test]
    fn trailing_zeros_belong_to_the_next_start_code() {
        // A NAL followed by trailing_zero_8bits and a four-byte start code.
        let data = [0, 0, 1, 0x41, 9, 0, 0, 0, 0, 1, 0x41, 8];
        let nals: Vec<&[u8]> = nal_units(&data).collect();
        assert_eq!(nals, vec![&[0x41, 9][..], &[0x41, 8][..]]);
    }

    #[test]
    fn empty_and_garbage_input_is_tolerated() {
        assert_eq!(nal_units(&[]).count(), 0);
        assert_eq!(nal_units(&[1, 2, 3, 4]).count(), 0);
        assert_eq!(nal_units(&[0, 0, 1]).count(), 0);
        assert_eq!(nal_units(&[0, 0, 1, 0, 0, 1]).count(), 0);
    }

    #[test]
    fn idr_detection() {
        let idr = stream(&[(SPS, true), (&[0x65, 0x88], false)]);
        let p = stream(&[(&[0x41, 0x9a], true)]);
        assert!(contains_idr(&idr));
        assert!(!contains_idr(&p));
    }

    #[test]
    fn parameter_sets_are_extracted() {
        let au = stream(&[
            (&[0x09, 0xf0], true),
            (SPS, true),
            (PPS, false),
            (&[0x65, 1], false),
        ]);
        let (sps, pps) = extract_parameter_sets(&au).unwrap();
        assert_eq!(&sps[..], SPS);
        assert_eq!(&pps[..], PPS);
        assert!(extract_parameter_sets(&stream(&[(&[0x41, 1], true)])).is_none());
    }

    #[test]
    fn length_prefixing_drops_aud() {
        let au = stream(&[(&[0x09, 0xf0], true), (&[0x65, 1, 2], true)]);
        let mut out = Vec::new();
        annexb_to_length_prefixed(&au, &mut out);
        assert_eq!(out, [0, 0, 0, 3, 0x65, 1, 2]);
    }

    #[test]
    fn avc_config_layout() {
        let cfg = avc_decoder_config(SPS, PPS).unwrap();
        assert_eq!(cfg[0], 1);
        assert_eq!(&cfg[1..4], &[0x42, 0xc0, 0x1f]);
        assert_eq!(cfg[4], 0xff);
        assert_eq!(cfg[5], 0xe1);
        assert_eq!(&cfg[6..8], &[0, 5]);
        assert_eq!(&cfg[8..13], SPS);
        assert_eq!(cfg[13], 1);
        assert_eq!(&cfg[14..16], &[0, 4]);
        assert_eq!(&cfg[16..20], PPS);
        assert_eq!(cfg.len(), 20);
    }

    #[test]
    fn avc_config_rejects_wrong_nal_types() {
        assert!(avc_decoder_config(&[0x41, 1, 2, 3], PPS).is_err());
        assert!(avc_decoder_config(SPS, &[0x41]).is_err());
        assert!(avc_decoder_config(&[0x67, 1], PPS).is_err());
        assert!(avc_decoder_config(SPS, &[]).is_err());
    }
}
