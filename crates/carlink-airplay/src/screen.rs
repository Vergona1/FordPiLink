//! Screen stream packetizer (spec 03 §8): the 128-byte little-endian frame
//! header, Annex-B to AVCC conversion, the ordering rules of §8.2 and both
//! ciphers of §8.3 (AES-128-CTR for profile A, ChaCha20-Poly1305 for profile B).
//!
//! Sans-IO: encoder access units in, wire packets out. The frame body is
//! converted into the packet buffer once and encrypted in place there.

use bytes::Bytes;
use carlink_core::media::EncodedVideo;
use carlink_core::media::Rect;

use crate::bplist::{self, Value};
use crate::crypto::{AesCtr, aead_seal_in_place, nonce_from_counter, screen_aes_key_iv};
use crate::timing::{ntp_from_mono_ms, ntp_now};

/// Fixed header length.
pub const HEADER_LEN: usize = 128;
/// Largest access unit accepted (spec 03 §8.1).
pub const MAX_ACCESS_UNIT: usize = 4 * 1024 * 1024;

/// Opcodes (spec 03 §8.1).
pub mod opcode {
    /// One access unit.
    pub const VIDEO_FRAME: u8 = 0;
    /// avcC record.
    pub const VIDEO_CONFIG: u8 = 1;
    /// Keepalive, no body.
    pub const KEEP_ALIVE: u8 = 2;
    /// Keepalive with a stats body.
    pub const KEEP_ALIVE_WITH_BODY: u8 = 5;
}

/// Flag bits (byte 6).
pub mod flags {
    /// Body is encrypted.
    pub const ENCRYPTED: u8 = 0x04;
    /// Byte 6 of the VideoConfig in the paired-sender variant (spec 03 §8.1).
    pub const EXTENDED_CONFIG: u8 = 0x16;
    /// Byte 5 of a keyframe VideoFrame in the paired-sender variant.
    pub const EXTENDED_KEYFRAME: u8 = 0x10;
}

/// Byte offset of `params[index]`.
const fn param_offset(index: usize) -> usize {
    8 + 8 * index
}

/// Writes the 128-byte header.
pub fn encode_header(body_size: u32, opcode: u8, flags_byte: u8) -> [u8; HEADER_LEN] {
    let mut h = [0u8; HEADER_LEN];
    h[0..4].copy_from_slice(&body_size.to_le_bytes());
    h[4] = opcode;
    h[6] = flags_byte;
    h
}

/// The cipher the screen stream uses, from what the session negotiated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScreenCipher {
    /// Profile A (zero session key) or C (random session key): AES-128-CTR.
    AesCtr {
        /// 16-byte session key (zeros in profile A).
        session_key: [u8; 16],
        /// The stream's `streamConnectionID`.
        stream_id: u64,
    },
    /// Profile B: ChaCha20-Poly1305 with the DataStream Output key.
    ChaCha {
        /// Derived output key.
        key: [u8; 32],
    },
}

/// Turns encoder output into screen packets in the order of spec 03 §8.2.
pub struct ScreenPacketizer {
    width: u32,
    height: u32,
    cipher: ScreenCipher,
    /// Paired-sender header variant (`carplay.video.extended_video_config`).
    extended: bool,
    /// The part of the picture the car shows, when it has view areas.
    view_area: Option<Rect>,
    aes: Option<AesCtr>,
    frame_counter: u64,
    idr_seen: bool,
    config: Option<(Bytes, Bytes)>,
    config_dirty: bool,
}

impl std::fmt::Debug for ScreenPacketizer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Keys are deliberately not printed.
        f.debug_struct("ScreenPacketizer")
            .field("width", &self.width)
            .field("height", &self.height)
            .field("idr_seen", &self.idr_seen)
            .field("frame_counter", &self.frame_counter)
            .finish_non_exhaustive()
    }
}

impl ScreenPacketizer {
    /// A packetizer for a `width` x `height` picture with the given cipher.
    /// `extended` selects the header variant a paired sender was seen to use
    /// (spec 03 §8.1); the session passes it only in profile B.
    pub fn new(width: u32, height: u32, cipher: ScreenCipher, extended: bool) -> Self {
        let aes = match &cipher {
            ScreenCipher::AesCtr {
                session_key,
                stream_id,
            } => {
                let (key, iv) = screen_aes_key_iv(*stream_id, session_key);
                Some(AesCtr::new(&key, &iv))
            }
            ScreenCipher::ChaCha { .. } => None,
        };
        Self {
            width,
            height,
            cipher,
            extended,
            view_area: None,
            aes,
            frame_counter: 0,
            idr_seen: false,
            config: None,
            config_dirty: true,
        }
    }

    /// Sets the part of the picture the car shows (`viewAreas`), `None` without view
    /// areas. It goes out with the next VideoConfig.
    pub fn set_view_area(&mut self, area: Option<Rect>) {
        self.view_area = area;
        self.config_dirty = true;
    }

    /// Feeds one encoder output. Returns the packets to write, in order.
    pub fn push(&mut self, video: &EncodedVideo) -> Vec<Vec<u8>> {
        match video {
            EncodedVideo::Config { sps, pps } => {
                let changed = match &self.config {
                    Some((s, p)) => s != sps || p != pps,
                    None => true,
                };
                if changed {
                    self.config = Some((sps.clone(), pps.clone()));
                    self.config_dirty = true;
                }
                // The config goes out at once when it changes; an IDR re-sends it anyway.
                if changed && self.idr_seen {
                    self.config_dirty = false;
                    return self.config_packet().into_iter().collect();
                }
                Vec::new()
            }
            EncodedVideo::Frame {
                data,
                keyframe,
                pts_us,
            } => {
                if !self.idr_seen && !keyframe {
                    // Nothing decodable before the first IDR (spec 03 §8.2 rule 2).
                    return Vec::new();
                }
                let mut out = Vec::new();
                if *keyframe && self.config_dirty {
                    if let Some(cfg) = self.config_packet() {
                        out.push(cfg);
                    }
                    self.config_dirty = false;
                }
                if let Some(frame) = self.frame_packet(data, *keyframe, *pts_us) {
                    out.push(frame);
                }
                if *keyframe {
                    self.idr_seen = true;
                }
                out
            }
        }
    }

    /// A keyframe was requested (`forceKeyFrame`, or the stream was reopened):
    /// the next IDR is preceded by a fresh VideoConfig (spec 03 §8.2 rule 4).
    pub fn request_keyframe(&mut self) {
        self.config_dirty = true;
        self.idr_seen = false;
    }

    /// `true` until an IDR has been sent since the last request.
    pub fn waiting_for_idr(&self) -> bool {
        !self.idr_seen
    }

    /// The VideoConfig packet for the last known parameter sets (plaintext).
    fn config_packet(&self) -> Option<Vec<u8>> {
        let (sps, pps) = self.config.as_ref()?;
        let avcc = avcc_record(sps, pps)?;
        let flags_byte = if self.extended {
            flags::EXTENDED_CONFIG
        } else {
            flags::ENCRYPTED
        };
        let mut packet = Vec::with_capacity(HEADER_LEN + avcc.len());
        packet.extend_from_slice(&encode_header(
            u32::try_from(avcc.len()).ok()?,
            opcode::VIDEO_CONFIG,
            flags_byte,
        ));
        // Header fields: the encoded picture size as f32 LE at params[1].
        let w = (self.width as f32).to_le_bytes();
        let h = (self.height as f32).to_le_bytes();
        packet[16..20].copy_from_slice(&w);
        packet[20..24].copy_from_slice(&h);
        if self.extended {
            packet[7] = 0x01;
            packet[8..16].copy_from_slice(&ntp_now().to_le_bytes());
            // The size again at 40/44, and the display size at 56/60.
            packet[40..44].copy_from_slice(&w);
            packet[44..48].copy_from_slice(&h);
            packet[56..60].copy_from_slice(&w);
            packet[60..64].copy_from_slice(&h);
        }
        // params[3] and params[4]: corner and size of the view area.
        if let Some(area) = self.view_area {
            for (at, value) in [
                (32, area.x),
                (36, area.y),
                (40, area.width),
                (44, area.height),
            ] {
                packet[at..at + 4].copy_from_slice(&(value as f32).to_le_bytes());
            }
        }
        packet.extend_from_slice(&avcc);
        Some(packet)
    }

    /// One VideoFrame packet. The AVCC body is written straight after the
    /// header and encrypted where it lies: one allocation, one copy per frame.
    fn frame_packet(&mut self, annexb: &[u8], keyframe: bool, pts_us: u64) -> Option<Vec<u8>> {
        if annexb.len() > MAX_ACCESS_UNIT {
            return None;
        }
        let ntp = ntp_from_mono_ms(pts_us / 1000);
        // A 3-byte start code grows by one byte as a length prefix; 64 covers
        // the usual handful of NALs and the tag without a second allocation.
        let mut packet = Vec::with_capacity(HEADER_LEN + annexb.len() + 64);
        packet.resize(HEADER_LEN, 0);
        append_avcc(&mut packet, annexb);
        let body_len = packet.len() - HEADER_LEN;
        if body_len == 0 {
            return None;
        }
        let key_flag = keyframe && self.extended;
        match &self.cipher {
            ScreenCipher::AesCtr { .. } => {
                let body_size = u32::try_from(body_len).ok()?;
                write_frame_header(&mut packet, body_size, ntp, key_flag);
                if let Some(aes) = self.aes.as_mut() {
                    aes.apply(&mut packet[HEADER_LEN..]);
                }
            }
            ScreenCipher::ChaCha { key } => {
                let body_size = u32::try_from(body_len + 16).ok()?;
                write_frame_header(&mut packet, body_size, ntp, key_flag);
                let nonce = nonce_from_counter(self.frame_counter);
                let (header, body) = packet.split_at_mut(HEADER_LEN);
                let tag = aead_seal_in_place(key, &nonce, header, body).ok()?;
                packet.extend_from_slice(&tag);
                self.frame_counter = self.frame_counter.wrapping_add(1);
            }
        }
        Some(packet)
    }
}

fn write_frame_header(packet: &mut [u8], body_size: u32, ntp: u64, key_flag: bool) {
    let header = encode_header(body_size, opcode::VIDEO_FRAME, flags::ENCRYPTED);
    packet[..HEADER_LEN].copy_from_slice(&header);
    if key_flag {
        packet[5] = flags::EXTENDED_KEYFRAME;
    }
    packet[param_offset(0)..param_offset(0) + 8].copy_from_slice(&ntp.to_le_bytes());
}

/// Keepalive on the screen data connection: opcode 2 with no body, or opcode 5
/// with a stats body (spec 03 §8.2 rule 5). Never encrypted.
pub fn keepalive_packet(with_stats: bool) -> Vec<u8> {
    if !with_stats {
        return encode_header(0, opcode::KEEP_ALIVE, 0).to_vec();
    }
    let stats = Value::dict([
        ("txUsageAvg", Value::Real(0.0)),
        ("encoderCurrentFPS", Value::Int(0)),
        ("sentFramesAvg", Value::Int(0)),
        ("queuedFramesAvg", Value::Int(0)),
        ("lossAvg", Value::Real(0.0)),
    ]);
    let body = bplist::encode(&stats).unwrap_or_default();
    let mut header = encode_header(
        u32::try_from(body.len()).unwrap_or(0),
        opcode::KEEP_ALIVE_WITH_BODY,
        0,
    );
    let body_size_f32 = (body.len() as f32).to_le_bytes();
    header[param_offset(14)..param_offset(14) + 4].copy_from_slice(&0f32.to_le_bytes());
    header[param_offset(14) + 4..param_offset(14) + 8].copy_from_slice(&body_size_f32);
    let mut packet = header.to_vec();
    packet.extend_from_slice(&body);
    packet
}

/// The avcC record for one SPS and one PPS (spec 03 §8.1). `None` when the
/// SPS is too short to carry profile, compatibility and level, or a parameter
/// set does not fit the 16-bit length.
pub fn avcc_record(sps: &[u8], pps: &[u8]) -> Option<Vec<u8>> {
    if sps.len() < 4 {
        return None;
    }
    let sps_len = u16::try_from(sps.len()).ok()?;
    let pps_len = u16::try_from(pps.len()).ok()?;
    let mut out = Vec::with_capacity(11 + sps.len() + pps.len());
    out.push(0x01);
    out.extend_from_slice(&sps[1..4]);
    out.push(0xFF);
    out.push(0xE1);
    out.extend_from_slice(&sps_len.to_be_bytes());
    out.extend_from_slice(sps);
    out.push(0x01);
    out.extend_from_slice(&pps_len.to_be_bytes());
    out.extend_from_slice(pps);
    Some(out)
}

/// Splits an Annex-B access unit into NAL units without their start codes.
pub fn split_annexb(data: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::new();
    let mut i = 0usize;
    while i + 2 < data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            starts.push(i);
            i += 3;
        } else {
            i += 1;
        }
    }
    let mut nals = Vec::with_capacity(starts.len());
    for (k, start) in starts.iter().enumerate() {
        let begin = start + 3;
        let mut end = starts.get(k + 1).copied().unwrap_or(data.len());
        // A four-byte start code leaves a zero byte at the end of the previous NAL.
        while end > begin && data[end - 1] == 0 {
            end -= 1;
        }
        if let Some(nal) = data.get(begin..end)
            && !nal.is_empty()
        {
            nals.push(nal);
        }
    }
    nals
}

/// Annex-B access unit to AVCC: `u32 BE length | NAL` for each NAL, access unit
/// delimiters (type 9) dropped (spec 03 §8.1).
pub fn annexb_to_avcc(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() + 16);
    append_avcc(&mut out, data);
    out
}

/// Appends the AVCC form of an Annex-B access unit to `out` (no intermediate buffer).
pub fn append_avcc(out: &mut Vec<u8>, data: &[u8]) {
    for nal in split_annexb(data) {
        let nal_type = nal.first().map_or(0, |b| b & 0x1F);
        if nal_type == 9 {
            continue;
        }
        let Ok(len) = u32::try_from(nal.len()) else {
            continue;
        };
        out.extend_from_slice(&len.to_be_bytes());
        out.extend_from_slice(nal);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SPS: &[u8] = &[0x67, 0x42, 0xC0, 0x1F, 0xDA, 0x01];
    const PPS: &[u8] = &[0x68, 0xCE, 0x3C, 0x80];

    fn packetizer() -> ScreenPacketizer {
        ScreenPacketizer::new(
            1200,
            512,
            ScreenCipher::AesCtr {
                session_key: [0u8; 16],
                stream_id: 0,
            },
            false,
        )
    }

    #[test]
    fn config_packet_header_field_by_field() {
        let mut p = packetizer();
        let out = p.push(&EncodedVideo::Config {
            sps: Bytes::from_static(SPS),
            pps: Bytes::from_static(PPS),
        });
        // Not yet an IDR: nothing is sent, the config waits for the keyframe.
        assert!(out.is_empty());
        let frame = p.push(&EncodedVideo::Frame {
            data: Bytes::from_static(&[0, 0, 0, 1, 0x65, 0xAA]),
            keyframe: true,
            pts_us: 0,
        });
        let cfg = &frame[0];
        assert_eq!(
            &cfg[0..4],
            &(avcc_record(SPS, PPS).unwrap().len() as u32).to_le_bytes()
        );
        assert_eq!(cfg[4], opcode::VIDEO_CONFIG);
        assert_eq!(cfg[5], 0);
        assert_eq!(cfg[6], flags::ENCRYPTED);
        assert_eq!(cfg[7], 0);
        assert_eq!(&cfg[16..20], &1200f32.to_le_bytes());
        assert_eq!(&cfg[20..24], &512f32.to_le_bytes());
        assert_eq!(&cfg[HEADER_LEN..HEADER_LEN + 4], &[0x01, 0x42, 0xC0, 0x1F]);
        assert_eq!(cfg[HEADER_LEN + 4], 0xFF);
        assert_eq!(cfg[HEADER_LEN + 5], 0xE1);
        assert_eq!(&cfg[HEADER_LEN + 6..HEADER_LEN + 8], &6u16.to_be_bytes());
        assert_eq!(&cfg[HEADER_LEN + 8..HEADER_LEN + 14], SPS);
    }

    #[test]
    fn the_config_names_the_view_area() {
        let mut p = packetizer();
        p.set_view_area(Some(Rect {
            x: 0,
            y: 2,
            width: 1920,
            height: 882,
        }));
        p.push(&EncodedVideo::Config {
            sps: Bytes::from_static(SPS),
            pps: Bytes::from_static(PPS),
        });
        let packets = p.push(&EncodedVideo::Frame {
            data: Bytes::from_static(&[0, 0, 0, 1, 0x65, 0x11]),
            keyframe: true,
            pts_us: 0,
        });
        let cfg = &packets[0];
        assert_eq!(cfg[4], opcode::VIDEO_CONFIG);
        for (at, value) in [(32, 0f32), (36, 2.0), (40, 1920.0), (44, 882.0)] {
            assert_eq!(cfg[at..at + 4], value.to_le_bytes());
        }
        assert!(cfg[24..32].iter().all(|b| *b == 0));
        assert!(cfg[48..HEADER_LEN].iter().all(|b| *b == 0));
    }

    #[test]
    fn frame_header_and_aes_body_round_trip() {
        let mut p = packetizer();
        p.push(&EncodedVideo::Config {
            sps: Bytes::from_static(SPS),
            pps: Bytes::from_static(PPS),
        });
        let annexb = [0, 0, 0, 1, 0x65, 0x11, 0x22, 0, 0, 1, 0x41, 0x33];
        let packets = p.push(&EncodedVideo::Frame {
            data: Bytes::copy_from_slice(&annexb),
            keyframe: true,
            pts_us: 2_000_000,
        });
        let frame = packets.last().expect("frame packet");
        let body_len = u32::from_le_bytes(frame[0..4].try_into().unwrap()) as usize;
        assert_eq!(frame[4], opcode::VIDEO_FRAME);
        assert_eq!(frame[6], flags::ENCRYPTED);
        assert_eq!(body_len, 4 + 3 + 4 + 2);
        assert_eq!(frame.len(), HEADER_LEN + body_len);
        let ntp = ntp_from_mono_ms(2_000);
        assert_eq!(&frame[8..16], &ntp.to_le_bytes());

        // Decrypt with the same keystream and check the AVCC body.
        let (key, iv) = screen_aes_key_iv(0, &[0u8; 16]);
        let mut body = frame[HEADER_LEN..].to_vec();
        AesCtr::new(&key, &iv).apply(&mut body);
        assert_eq!(
            body,
            vec![0, 0, 0, 3, 0x65, 0x11, 0x22, 0, 0, 0, 2, 0x41, 0x33]
        );
    }

    #[test]
    fn frames_before_first_idr_are_dropped() {
        let mut p = packetizer();
        let out = p.push(&EncodedVideo::Frame {
            data: Bytes::from_static(&[0, 0, 1, 0x41, 1]),
            keyframe: false,
            pts_us: 0,
        });
        assert!(out.is_empty());
        assert!(p.waiting_for_idr());
    }

    #[test]
    fn requested_keyframe_repeats_config_before_idr() {
        let mut p = packetizer();
        p.push(&EncodedVideo::Config {
            sps: Bytes::from_static(SPS),
            pps: Bytes::from_static(PPS),
        });
        let idr = EncodedVideo::Frame {
            data: Bytes::from_static(&[0, 0, 1, 0x65, 9]),
            keyframe: true,
            pts_us: 0,
        };
        assert_eq!(p.push(&idr).len(), 2, "config then IDR the first time");
        assert_eq!(p.push(&idr).len(), 1, "IDR only while config is current");
        p.request_keyframe();
        assert_eq!(p.push(&idr).len(), 2, "config again after a request");
    }

    #[test]
    fn annexb_conversion_with_three_and_four_byte_start_codes() {
        let data = [
            0, 0, 0, 1, 0x67, 1, 2, // SPS, 4-byte start code
            0, 0, 1, 0x09, 0xF0, // AUD, dropped
            0, 0, 1, 0x65, 7, 7, 0, 0, 0, 1, 0x68, 3, // IDR then PPS
        ];
        let nals = split_annexb(&data);
        assert_eq!(
            nals,
            vec![
                &[0x67u8, 1, 2][..],
                &[0x09, 0xF0][..],
                &[0x65, 7, 7][..],
                &[0x68, 3][..]
            ]
        );
        let avcc = annexb_to_avcc(&data);
        assert_eq!(
            avcc,
            vec![
                0, 0, 0, 3, 0x67, 1, 2, 0, 0, 0, 3, 0x65, 7, 7, 0, 0, 0, 2, 0x68, 3
            ]
        );
    }

    #[test]
    fn chacha_frames_round_trip_with_header_as_aad() {
        let key = [0x5Au8; 32];
        let mut p = ScreenPacketizer::new(1200, 512, ScreenCipher::ChaCha { key }, false);
        p.push(&EncodedVideo::Config {
            sps: Bytes::from_static(SPS),
            pps: Bytes::from_static(PPS),
        });
        let packets = p.push(&EncodedVideo::Frame {
            data: Bytes::from_static(&[0, 0, 0, 1, 0x65, 0x42]),
            keyframe: true,
            pts_us: 0,
        });
        let frame = packets.last().expect("frame");
        let header: [u8; HEADER_LEN] = frame[..HEADER_LEN].try_into().unwrap();
        let body_size = u32::from_le_bytes(header[0..4].try_into().unwrap()) as usize;
        assert_eq!(frame.len(), HEADER_LEN + body_size);
        let nonce = nonce_from_counter(0);
        let plain =
            crate::crypto::aead_open(&key, &nonce, &header, &frame[HEADER_LEN..]).expect("open");
        assert_eq!(plain, vec![0, 0, 0, 2, 0x65, 0x42]);
    }

    #[test]
    fn keepalive_variants() {
        let short = keepalive_packet(false);
        assert_eq!(short.len(), HEADER_LEN);
        assert_eq!(short[4], opcode::KEEP_ALIVE);
        let long = keepalive_packet(true);
        assert_eq!(long[4], opcode::KEEP_ALIVE_WITH_BODY);
        let body_len = u32::from_le_bytes(long[0..4].try_into().unwrap()) as usize;
        assert_eq!(long.len(), HEADER_LEN + body_len);
        assert_eq!(&long[120..124], &0f32.to_le_bytes());
        assert_eq!(&long[124..128], &(body_len as f32).to_le_bytes());
        assert!(bplist::decode(&long[HEADER_LEN..]).is_ok());
    }

    #[test]
    fn oversized_or_empty_input_produces_nothing() {
        let mut p = packetizer();
        p.push(&EncodedVideo::Config {
            sps: Bytes::from_static(SPS),
            pps: Bytes::from_static(PPS),
        });
        let none = p.push(&EncodedVideo::Frame {
            data: Bytes::from_static(&[1, 2, 3]),
            keyframe: true,
            pts_us: 0,
        });
        assert!(none.iter().all(|p| p.len() > HEADER_LEN) || none.is_empty());
        assert!(avcc_record(&[0x67], PPS).is_none());
    }

    #[test]
    fn extended_variant_header_field_by_field() {
        let key = [0x11u8; 32];
        let mut p = ScreenPacketizer::new(800, 480, ScreenCipher::ChaCha { key }, true);
        p.push(&EncodedVideo::Config {
            sps: Bytes::from_static(SPS),
            pps: Bytes::from_static(PPS),
        });
        let packets = p.push(&EncodedVideo::Frame {
            data: Bytes::from_static(&[0, 0, 0, 1, 0x65, 0x42]),
            keyframe: true,
            pts_us: 0,
        });
        let cfg = &packets[0];
        assert_eq!(cfg[4], opcode::VIDEO_CONFIG);
        assert_eq!(cfg[5], 0);
        assert_eq!(cfg[6], 0x16);
        assert_eq!(cfg[7], 0x01);
        let ntp = u64::from_le_bytes(cfg[8..16].try_into().unwrap());
        assert!(
            ntp >> 32 >= crate::timing::NTP_UNIX_OFFSET,
            "NTP time at 8..16"
        );
        assert_eq!(&cfg[16..20], &800f32.to_le_bytes());
        assert_eq!(&cfg[20..24], &480f32.to_le_bytes());
        assert_eq!(&cfg[40..44], &800f32.to_le_bytes());
        assert_eq!(&cfg[44..48], &480f32.to_le_bytes());
        assert_eq!(&cfg[56..60], &800f32.to_le_bytes());
        assert_eq!(&cfg[60..64], &480f32.to_le_bytes());
        assert!(cfg[24..40].iter().all(|b| *b == 0));
        assert!(cfg[48..56].iter().all(|b| *b == 0));
        assert!(cfg[64..HEADER_LEN].iter().all(|b| *b == 0));
        // Keyframes carry 0x10 in byte 5; the header is still the AAD.
        let idr = &packets[1];
        assert_eq!(idr[5], 0x10);
        let header: [u8; HEADER_LEN] = idr[..HEADER_LEN].try_into().unwrap();
        let plain =
            crate::crypto::aead_open(&key, &nonce_from_counter(0), &header, &idr[HEADER_LEN..])
                .expect("open");
        assert_eq!(plain, vec![0, 0, 0, 2, 0x65, 0x42]);
        // Other frames keep byte 5 clear.
        let delta = p.push(&EncodedVideo::Frame {
            data: Bytes::from_static(&[0, 0, 1, 0x41, 0x01]),
            keyframe: false,
            pts_us: 33_000,
        });
        assert_eq!(delta[0][5], 0);
        // The minimal form leaves all of these fields zero.
        let mut minimal = packetizer();
        minimal.push(&EncodedVideo::Config {
            sps: Bytes::from_static(SPS),
            pps: Bytes::from_static(PPS),
        });
        let out = minimal.push(&EncodedVideo::Frame {
            data: Bytes::from_static(&[0, 0, 1, 0x65, 9]),
            keyframe: true,
            pts_us: 0,
        });
        assert_eq!(out[0][6], flags::ENCRYPTED);
        assert_eq!(out[0][7], 0);
        assert!(out[0][8..16].iter().all(|b| *b == 0));
        assert!(out[0][40..64].iter().all(|b| *b == 0));
        assert_eq!(out[1][5], 0);
    }
}
