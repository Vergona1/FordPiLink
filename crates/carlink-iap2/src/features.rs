//! Feature messages (spec 02 §6): NMEA checks, vehicle status, now playing,
//! call and communications answers, power, CarPlay start parsing.
//!
//! Pure functions from typed values to [`Message`]s and back. Nothing here
//! performs I/O.

use std::collections::BTreeSet;
use std::net::IpAddr;

use carlink_core::{
    CallStatus, CarCallCommand, CarHidMessage, CarPlayStartHint, Iap2VehicleStatus, SeekTo,
};
use tracing::warn;

use crate::Iap2Error;
use crate::csm::{Message, Param, id};
use crate::{CallStateUpdate, NowPlayingUpdate};

/// Vehicle status parameter ids that we request (spec 02 §6.3).
pub const VEHICLE_STATUS_FIELDS: [u16; 4] = [3, 4, 5, 6];

/// Location sentence names in the order of the car's component 22 flags
/// (17..=23) and of our `StartLocationInformation` flags (1..=7).
pub const SENTENCES: [&str; 7] = [
    "GPGGA", "GPRMC", "GPGSV", "PASCD", "PAGCD", "PAACD", "GPHDT",
];

/// Removes a trailing CR, LF or CR LF.
pub fn strip_line_end(s: &str) -> &str {
    s.trim_end_matches(['\r', '\n'])
}

/// Validates the `*HH` XOR checksum of an NMEA sentence (spec 02 §6.2).
/// Accepts a sentence with or without its line ending.
pub fn nmea_checksum_ok(sentence: &str) -> bool {
    let s = strip_line_end(sentence);
    let Some(body) = s.strip_prefix('$') else {
        return false;
    };
    let Some((data, check)) = body.rsplit_once('*') else {
        return false;
    };
    if check.len() != 2 {
        return false;
    }
    let Ok(expected) = u8::from_str_radix(check, 16) else {
        return false;
    };
    data.bytes().fold(0u8, |acc, b| acc ^ b) == expected
}

/// Bit of `StartLocationInformation` for a sentence name.
pub fn sentence_flag(name: &str) -> Option<u16> {
    SENTENCES
        .iter()
        .position(|s| *s == name)
        .map(|i| u16::try_from(i + 1).unwrap_or(0))
}

/// Name of a sentence from its id in the location component (17..=23).
pub fn sentence_name_for_component_id(component_id: u16) -> Option<&'static str> {
    match component_id {
        17..=23 => SENTENCES.get(usize::from(component_id - 17)).copied(),
        _ => None,
    }
}

/// Builds `StartLocationInformation` (0xFFFA) with the flags of the given
/// sentence names. Returns `None` when no name is known.
pub fn start_location(names: &[&str]) -> Option<Message> {
    let mut m = Message::new(id::START_LOCATION_INFORMATION);
    let mut any = false;
    for name in names {
        if let Some(flag) = sentence_flag(name) {
            m = m.flag(flag);
            any = true;
        }
    }
    any.then_some(m)
}

/// Parses `VehicleStatusUpdate` (0xA101). Unknown parameters are kept raw.
pub fn parse_vehicle_status(msg: &Message) -> Iap2VehicleStatus {
    let mut status = Iap2VehicleStatus {
        range: msg.u16_value(3),
        outside_temperature: msg.param(4).and_then(Param::as_i16),
        inside_temperature: msg.param(5).and_then(Param::as_i16),
        range_warning: msg.bool_value(6),
        other: Vec::new(),
    };
    for p in &msg.params {
        if !matches!(p.id, 3..=6) {
            status.other.push((p.id, p.data.to_vec()));
        }
    }
    status
}

/// Longest part of a refused address that is logged.
const LOGGED_ADDRESS_CHARS: usize = 64;

/// Parses `CarPlayStartSession` (0x4301). Only text that is an IP address is
/// kept; a `%zone` suffix is removed.
pub fn parse_carplay_start(msg: &Message) -> CarPlayStartHint {
    let mut addresses = Vec::new();
    if let Some(group) = msg.group_value(0) {
        for m in group.iter().filter(|m| m.id == 0) {
            let text = m.as_text();
            let bare = text.split('%').next().unwrap_or("").trim().to_string();
            if bare.parse::<IpAddr>().is_ok() {
                addresses.push(bare);
            } else {
                let shown: String = text.chars().take(LOGGED_ADDRESS_CHARS).collect();
                warn!(address = ?shown, "iap2: CarPlayStartSession address is not an IP address; dropped");
            }
        }
    }
    let port = msg
        .param(2)
        .and_then(Param::as_u32)
        .and_then(|p| u16::try_from(p).ok())
        .filter(|p| *p != 0);
    CarPlayStartHint {
        addresses,
        port,
        device_id: msg.text_value(3).filter(|s| !s.is_empty()),
        public_key: msg.text_value(4).filter(|s| !s.is_empty()),
        source_version: msg.text_value(5).filter(|s| !s.is_empty()),
    }
}

/// A telephone number out of `InitiateCall`: a `tel:` prefix and the usual
/// separators are removed. Anything that is not a number (a FaceTime address,
/// control characters) gives `None`, because the text ends up in a dial command.
fn dial_number(text: &str) -> Option<String> {
    let text = text.trim();
    let text = match text.get(..4) {
        Some(prefix) if prefix.eq_ignore_ascii_case("tel:") => &text[4..],
        _ => text,
    };
    let number: String = text
        .chars()
        .filter(|c| !matches!(c, ' ' | '-' | '.' | '(' | ')'))
        .collect();
    let dialable = number
        .chars()
        .all(|c| c.is_ascii_digit() || matches!(c, '+' | '*' | '#' | ','));
    (dialable && number.contains(|c: char| c.is_ascii_digit())).then_some(number)
}

/// Parses the car's call control, 0x415A to 0x4161 (spec 02 §6.4). `None`
/// when the message is malformed or asks for something without a meaning here.
/// `AcceptCall` and `EndCall` without their action parameter mean the plain
/// action (value 0): the driver pressed the button.
pub fn parse_call_control(msg: &Message) -> Option<CarCallCommand> {
    // Absent is 0; present but malformed is `None`.
    let action = || msg.param(0).map_or(Some(0), Param::as_u8);
    Some(match msg.id {
        id::INITIATE_CALL => match msg.u8_value(0)? {
            0 => CarCallCommand::Dial(dial_number(&msg.text_value(1)?)?),
            1 => CarCallCommand::Voicemail,
            2 => CarCallCommand::Redial,
            _ => return None,
        },
        id::ACCEPT_CALL => match action()? {
            0 => CarCallCommand::Accept { end_current: false },
            1 => CarCallCommand::Accept { end_current: true },
            _ => return None,
        },
        id::END_CALL => match action()? {
            0 => CarCallCommand::End { all: false },
            1 => CarCallCommand::End { all: true },
            _ => return None,
        },
        id::SWAP_CALLS => CarCallCommand::Swap,
        id::MERGE_CALLS => CarCallCommand::Merge,
        id::HOLD_STATUS_UPDATE => CarCallCommand::Hold(msg.bool_value(0)?),
        id::MUTE_STATUS_UPDATE => CarCallCommand::Mute(msg.bool_value(0)?),
        id::SEND_DTMF => CarCallCommand::Dtmf(match msg.u8_value(0)? {
            digit @ 0..=9 => char::from(b'0' + digit),
            10 => '*',
            11 => '#',
            _ => return None,
        }),
        _ => return None,
    })
}

/// Parses `SetNowPlayingInformation` (0x5003): the elapsed time in
/// milliseconds, the unit of the field we report it with (spec 02 §6.5). A
/// queue index alone gives `None`; we announce no queue.
pub fn parse_seek(msg: &Message) -> Option<SeekTo> {
    let elapsed_ms = msg.param(0).and_then(Param::as_u32)?;
    Some(SeekTo::Absolute {
        seconds: f64::from(elapsed_ms) / 1000.0,
    })
}

/// Parses `StartHID`, `AccessoryHIDReport` and `StopHID` (spec 02 §6.7).
/// `None` when a required parameter is missing.
pub fn parse_hid(msg: &Message) -> Option<CarHidMessage> {
    let component = msg.u16_value(0)?;
    Some(match msg.id {
        id::START_HID => CarHidMessage::Start {
            component,
            descriptor: msg.param(4)?.data.clone(),
        },
        id::ACCESSORY_HID_REPORT => CarHidMessage::Report {
            component,
            report: msg.param(1)?.data.clone(),
        },
        id::STOP_HID => CarHidMessage::Stop { component },
        _ => return None,
    })
}

/// `NowPlayingUpdate` (0x5001). Each field is sent only when the car asked
/// for it in `StartNowPlayingUpdates` (spec 02 §6.5): `media_fields` for group
/// 0 and `playback_fields` for group 1. An empty set means the car asked for
/// nothing in that group. A group with no fields is left out, so the message
/// may have no parameters; such a message is not worth sending.
pub fn now_playing_message(
    np: &NowPlayingUpdate,
    media_fields: &BTreeSet<u16>,
    playback_fields: &BTreeSet<u16>,
) -> Result<Message, Iap2Error> {
    let wanted = |set: &BTreeSet<u16>, field: u16| set.contains(&field);
    let mut media = Vec::new();
    if wanted(media_fields, 1) {
        media.push(Param::text(1, &np.title));
    }
    if let Some(artist) = &np.artist
        && wanted(media_fields, 12)
    {
        media.push(Param::text(12, artist));
    }
    if let Some(album) = &np.album
        && wanted(media_fields, 6)
    {
        media.push(Param::text(6, album));
    }
    if let Some(duration) = np.duration_ms
        && wanted(media_fields, 4)
    {
        media.push(Param {
            id: 4,
            data: bytes::Bytes::copy_from_slice(&duration.to_be_bytes()),
        });
    }
    let status = if np.playing { 1u8 } else { 2u8 };
    let mut playback = Vec::new();
    if wanted(playback_fields, 0) {
        playback.push(Param {
            id: 0,
            data: bytes::Bytes::copy_from_slice(&[status]),
        });
    }
    if let Some(position) = np.position_ms
        && wanted(playback_fields, 1)
    {
        playback.push(Param {
            id: 1,
            data: bytes::Bytes::copy_from_slice(&position.to_be_bytes()),
        });
    }
    if wanted(playback_fields, 12) {
        playback.push(Param {
            id: 12,
            data: bytes::Bytes::copy_from_slice(&100u16.to_be_bytes()),
        });
    }
    let mut message = Message::new(id::NOW_PLAYING_UPDATE);
    if !media.is_empty() {
        message = message.group(0, &media)?;
    }
    if !playback.is_empty() {
        message = message.group(1, &playback)?;
    }
    Ok(message)
}

/// The empty reset sent in answer to `StartNowPlayingUpdates` (spec 02 §6.5,
/// stopped state, empty app name and bundle id).
pub fn now_playing_reset() -> Result<Message, Iap2Error> {
    Message::new(id::NOW_PLAYING_UPDATE).group(
        1,
        &[
            Param::raw(0, &[0]),
            Param::raw(7, &[0]),
            Param::raw(16, &[0]),
        ],
    )
}

/// Maps our call phase to the iAP2 `CallStateUpdateStatus` enum. `Alerting`
/// is Ringing (2) for an incoming call and Connecting (3) for an outgoing one.
pub const fn call_status_code(status: CallStatus, incoming: bool) -> u8 {
    match status {
        CallStatus::Idle => 0,
        CallStatus::Dialing => 1,
        CallStatus::Incoming => 2,
        CallStatus::Alerting => {
            if incoming {
                2
            } else {
                3
            }
        }
        CallStatus::Active => 4,
        CallStatus::Held => 5,
    }
}

/// `CallStateUpdate` (0x4155) with exactly the requested fields (plus the
/// required status). `call` is the update and the stable call UUID.
pub fn call_state_message(
    call: Option<(&CallStateUpdate, &str)>,
    requested: &BTreeSet<u16>,
) -> Message {
    let status = call.map_or(0, |(c, _)| call_status_code(c.status, c.incoming));
    let mut m = Message::new(id::CALL_STATE_UPDATE);
    if requested.contains(&0)
        && let Some(number) = call.and_then(|(c, _)| c.number.as_deref())
    {
        m = m.text(0, number);
    }
    if requested.contains(&1)
        && let Some(name) = call.and_then(|(c, _)| c.name.as_deref())
    {
        m = m.text(1, name);
    }
    m = m.u8(2, status);
    if requested.contains(&3)
        && let Some((c, _)) = call
    {
        m = m.u8(3, if c.incoming { 1 } else { 2 });
    }
    if requested.contains(&4)
        && let Some((_, uuid)) = call
    {
        m = m.text(4, uuid);
    }
    m
}

/// `CommunicationsUpdate` (0x4158) answering the requested fields only.
/// Field 10 carries `call_count`. The other answers are fixed: five bars,
/// registered at home, carrier "Mobile", cellular and telephony enabled
/// (spec 02 §6.4).
pub fn communications_message(requested: &BTreeSet<u16>, call_count: u8) -> Message {
    let mut m = Message::new(id::COMMUNICATIONS_UPDATE);
    for field in requested.iter().copied() {
        m = match field {
            0 => m.u8(0, 5),
            1 => m.u8(1, 4),
            2 | 7..=9 | 12..=17 => m.bool(field, false),
            4 => m.text(4, "Mobile"),
            5 | 6 => m.bool(field, true),
            10 => m.u8(10, call_count),
            11 => m.u8(11, 0),
            _ => m,
        };
    }
    m
}

/// One `PowerUpdate` (0xAE01) carrying a single parameter (spec 02 §6.1).
pub fn power_update(field: u16, max_current_ma: u16, battery_percent: u8) -> Option<Message> {
    let m = Message::new(id::POWER_UPDATE);
    Some(match field {
        0 => m.u16(0, max_current_ma),
        1 => m.bool(1, true),
        4 => m.bool(4, true),
        5 => m.u8(5, 1),
        6 => m.u16(6, u16::from(battery_percent)),
        _ => return None,
    })
}

/// Power fields we answer `StartPowerUpdates` with, in wire order.
pub const POWER_FIELDS: [u16; 5] = [0, 1, 4, 5, 6];

/// `DeviceUUIDUpdate` from a generated UUID string.
pub fn device_uuid_message(uuid: &str) -> Message {
    Message::new(id::DEVICE_UUID_UPDATE).text(0, uuid)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nmea_checksums_from_spec() {
        assert!(nmea_checksum_ok(
            "$GPGGA,120000.00,4851.402000,N,00221.102000,E,6,17,0.8,35.0,M,44.8,M,,*54"
        ));
        assert!(nmea_checksum_ok(
            "$GPRMC,120000.00,A,4851.402000,N,00221.102000,E,21.208,218.18,210926,,,E*50"
        ));
        assert!(nmea_checksum_ok(
            "$PASCD,43200.000,C,D,1,1,0.00,10.556*42\r\n"
        ));
        assert!(!nmea_checksum_ok("$PASCD,43200.000,C,D,1,1,0.00,10.556*43"));
        assert!(!nmea_checksum_ok("GPGGA,1*00"));
        assert!(!nmea_checksum_ok("$GPGGA,1*0"));
    }

    #[test]
    fn sentence_flags_and_component_ids() {
        assert_eq!(sentence_flag("GPGGA"), Some(1));
        assert_eq!(sentence_flag("GPHDT"), Some(7));
        assert_eq!(sentence_flag("XXXXX"), None);
        assert_eq!(sentence_name_for_component_id(20), Some("PASCD"));
        assert_eq!(sentence_name_for_component_id(16), None);
    }

    #[test]
    fn start_location_spec_vector() {
        let m = start_location(&["GPGGA", "GPRMC", "PASCD"]).unwrap();
        assert_eq!(
            m.encode().unwrap().as_ref(),
            &[
                0x40, 0x40, 0x00, 0x12, 0xFF, 0xFA, 0x00, 0x04, 0x00, 0x01, 0x00, 0x04, 0x00, 0x02,
                0x00, 0x04, 0x00, 0x04
            ]
        );
        assert!(start_location(&["NOPE"]).is_none());
    }

    #[test]
    fn now_playing_reset_matches_spec_vector() {
        let expected = [
            0x40, 0x40, 0x00, 0x19, 0x50, 0x01, 0x00, 0x13, 0x00, 0x01, 0x00, 0x05, 0x00, 0x00,
            0x00, 0x00, 0x05, 0x00, 0x07, 0x00, 0x00, 0x05, 0x00, 0x10, 0x00,
        ];
        assert_eq!(
            now_playing_reset().unwrap().encode().unwrap().as_ref(),
            &expected
        );
    }

    #[test]
    fn vehicle_status_parses_and_keeps_unknown() {
        let msg = Message::new(id::VEHICLE_STATUS_UPDATE)
            .u16(3, 412)
            .with(4, (-3i16).to_be_bytes())
            .with(5, 21i16.to_be_bytes())
            .bool(6, false)
            .u8(17, 1);
        let s = parse_vehicle_status(&msg);
        assert_eq!(s.range, Some(412));
        assert_eq!(s.outside_temperature, Some(-3));
        assert_eq!(s.inside_temperature, Some(21));
        assert_eq!(s.range_warning, Some(false));
        assert_eq!(s.other, vec![(17, vec![1])]);
    }

    #[test]
    fn carplay_start_parses_group_and_fields() {
        let group = [Param::text(0, "fe80::1%en3"), Param::text(0, "fe80::2")];
        let msg = Message::new(id::CARPLAY_START_SESSION)
            .group(0, &group)
            .unwrap()
            .u32(2, 7000)
            .text(3, "DEV")
            .text(4, "KEY")
            .text(5, "360.14");
        let hint = parse_carplay_start(&msg);
        assert_eq!(
            hint.addresses,
            vec!["fe80::1".to_string(), "fe80::2".to_string()]
        );
        assert_eq!(hint.port, Some(7000));
        assert_eq!(hint.device_id.as_deref(), Some("DEV"));
        assert_eq!(hint.public_key.as_deref(), Some("KEY"));
        assert_eq!(hint.source_version.as_deref(), Some("360.14"));
    }

    #[test]
    fn communications_only_requested_fields() {
        let req: BTreeSet<u16> = [0, 4, 5].into_iter().collect();
        let m = communications_message(&req, 0);
        assert_eq!(m.params.len(), 3);
        assert_eq!(m.u8_value(0), Some(5));
        assert_eq!(m.text_value(4).as_deref(), Some("Mobile"));
        assert_eq!(m.bool_value(5), Some(true));
    }

    #[test]
    fn call_state_always_carries_status() {
        let req: BTreeSet<u16> = [0, 3].into_iter().collect();
        let call = CallStateUpdate {
            status: CallStatus::Incoming,
            incoming: true,
            number: Some("+15551234".into()),
            name: None,
        };
        let m = call_state_message(Some((&call, "uuid-1")), &req);
        assert_eq!(m.u8_value(2), Some(2));
        assert_eq!(m.text_value(0).as_deref(), Some("+15551234"));
        assert_eq!(m.u8_value(3), Some(1));
        assert!(!m.has(4));
        let none = call_state_message(None, &req);
        assert_eq!(none.u8_value(2), Some(0));
    }

    #[test]
    fn power_fields_encode() {
        assert_eq!(
            power_update(0, 1000, 98)
                .unwrap()
                .encode()
                .unwrap()
                .as_ref(),
            &[
                0x40, 0x40, 0x00, 0x0C, 0xAE, 0x01, 0x00, 0x06, 0x00, 0x00, 0x03, 0xE8
            ]
        );
        assert_eq!(
            power_update(1, 0, 0).unwrap().encode().unwrap().as_ref(),
            &[
                0x40, 0x40, 0x00, 0x0B, 0xAE, 0x01, 0x00, 0x05, 0x00, 0x01, 0x01
            ]
        );
        assert!(power_update(9, 0, 0).is_none());
    }

    #[test]
    fn now_playing_update_has_two_groups() {
        let np = NowPlayingUpdate {
            title: "Song".into(),
            artist: Some("Artist".into()),
            album: None,
            duration_ms: Some(180_000),
            position_ms: Some(1_000),
            playing: true,
        };
        let m = now_playing_message(&np, &fields(&[1, 4, 6, 12]), &fields(&[0, 1, 12])).unwrap();
        assert_eq!(m.group_value(0).unwrap().len(), 3);
        assert_eq!(m.group_value(1).unwrap().len(), 3);
    }

    fn fields(values: &[u16]) -> BTreeSet<u16> {
        values.iter().copied().collect()
    }

    #[test]
    fn now_playing_sends_the_jaguar_requested_fields() {
        let np = NowPlayingUpdate {
            title: "Song".into(),
            artist: Some("Band".into()),
            album: Some("Record".into()),
            duration_ms: Some(180_000),
            position_ms: Some(1_000),
            playing: true,
        };
        let media = fields(&[1, 4, 6, 12, 18, 26]);
        let playback: BTreeSet<u16> = (0..=7).chain(12..=16).collect();
        let m = now_playing_message(&np, &media, &playback).unwrap();
        let media_ids: Vec<u16> = m.group_value(0).unwrap().iter().map(|p| p.id).collect();
        let playback_ids: Vec<u16> = m.group_value(1).unwrap().iter().map(|p| p.id).collect();
        assert_eq!(media_ids, vec![1, 12, 6, 4]);
        assert_eq!(playback_ids, vec![0, 1, 12]);
    }

    #[test]
    fn now_playing_sends_only_title_and_status_when_asked() {
        let np = NowPlayingUpdate {
            title: "Song".into(),
            artist: Some("Band".into()),
            album: None,
            duration_ms: Some(180_000),
            position_ms: Some(1_000),
            playing: true,
        };
        let m = now_playing_message(&np, &fields(&[1]), &fields(&[0])).unwrap();
        let media = m.group_value(0).unwrap();
        let playback = m.group_value(1).unwrap();
        assert_eq!(media.len(), 1);
        assert_eq!(media[0].id, 1);
        assert_eq!(playback.len(), 1);
        assert_eq!(playback[0].id, 0);
    }

    #[test]
    fn now_playing_omits_a_group_with_no_requested_field() {
        let np = NowPlayingUpdate {
            title: "Song".into(),
            playing: true,
            ..Default::default()
        };
        let m = now_playing_message(&np, &fields(&[9]), &fields(&[0])).unwrap();
        assert!(m.group_value(0).is_none());
        assert_eq!(m.group_value(1).unwrap().len(), 1);
    }

    #[test]
    fn now_playing_sends_nothing_for_an_empty_request() {
        let np = NowPlayingUpdate {
            title: "Song".into(),
            playing: true,
            ..Default::default()
        };
        let m = now_playing_message(&np, &fields(&[]), &fields(&[0])).unwrap();
        assert!(m.group_value(0).is_none());
        assert_eq!(m.group_value(1).unwrap().len(), 1);
        let m = now_playing_message(&np, &fields(&[]), &fields(&[])).unwrap();
        assert!(m.params.is_empty());
    }

    #[test]
    fn carplay_start_keeps_only_ip_addresses() {
        let group = [
            Param::text(0, "fe80::1"),
            Param::text(0, "fe80::2%en3"),
            Param::text(0, "evil.example/../x"),
            Param::text(0, ""),
            Param::text(0, "192.168.1.2"),
        ];
        let msg = Message::new(id::CARPLAY_START_SESSION)
            .group(0, &group)
            .unwrap();
        assert_eq!(
            parse_carplay_start(&msg).addresses,
            vec!["fe80::1", "fe80::2", "192.168.1.2"]
        );
    }

    #[test]
    fn call_control_maps_every_message() {
        use CarCallCommand as C;
        let dial = |t: &str| Message::new(id::INITIATE_CALL).u8(0, 0).text(1, t);
        let end_current = true;
        let cases = [
            (
                dial("tel:+1 (555) 123-4567"),
                Some(C::Dial("+15551234567".into())),
            ),
            (dial("*69#"), Some(C::Dial("*69#".into()))),
            (dial("me@example.com"), None),
            (dial("555;\rAT+CHUP"), None),
            (dial(""), None),
            (Message::new(id::INITIATE_CALL).u8(0, 0), None),
            (Message::new(id::INITIATE_CALL).u8(0, 1), Some(C::Voicemail)),
            (Message::new(id::INITIATE_CALL).u8(0, 2), Some(C::Redial)),
            (Message::new(id::INITIATE_CALL).u8(0, 9), None),
            (
                Message::new(id::ACCEPT_CALL).u8(0, 0),
                Some(C::Accept {
                    end_current: !end_current,
                }),
            ),
            (
                Message::new(id::ACCEPT_CALL).u8(0, 1),
                Some(C::Accept { end_current }),
            ),
            (Message::new(id::ACCEPT_CALL).u8(0, 7), None),
            (Message::new(id::END_CALL), Some(C::End { all: false })),
            (
                Message::new(id::END_CALL).u8(0, 1),
                Some(C::End { all: true }),
            ),
            (Message::new(id::END_CALL).u16(0, 1), None),
            (Message::new(id::SWAP_CALLS), Some(C::Swap)),
            (Message::new(id::MERGE_CALLS), Some(C::Merge)),
            (
                Message::new(id::HOLD_STATUS_UPDATE).bool(0, true),
                Some(C::Hold(true)),
            ),
            (Message::new(id::HOLD_STATUS_UPDATE), None),
            (
                Message::new(id::MUTE_STATUS_UPDATE).bool(0, false),
                Some(C::Mute(false)),
            ),
            (Message::new(id::SEND_DTMF).u8(0, 7), Some(C::Dtmf('7'))),
            (Message::new(id::SEND_DTMF).u8(0, 10), Some(C::Dtmf('*'))),
            (Message::new(id::SEND_DTMF).u8(0, 11), Some(C::Dtmf('#'))),
            (Message::new(id::SEND_DTMF).u8(0, 12), None),
        ];
        for (msg, want) in cases {
            assert_eq!(parse_call_control(&msg), want, "{msg:?}");
        }
    }

    #[test]
    fn seek_and_hid_messages_parse() {
        let seek = Message::new(id::SET_NOW_PLAYING_INFORMATION).u32(0, 92_500);
        assert_eq!(parse_seek(&seek), Some(SeekTo::Absolute { seconds: 92.5 }));
        let queue = Message::new(id::SET_NOW_PLAYING_INFORMATION).u32(1, 3);
        assert_eq!(parse_seek(&queue), None);

        let start = Message::new(id::START_HID).u16(0, 5).with(4, [0x05, 0x0C]);
        assert_eq!(
            parse_hid(&start),
            Some(CarHidMessage::Start {
                component: 5,
                descriptor: bytes::Bytes::from_static(&[0x05, 0x0C]),
            })
        );
        let report = Message::new(id::ACCESSORY_HID_REPORT)
            .u16(0, 5)
            .with(1, [0xCD]);
        assert_eq!(
            parse_hid(&report),
            Some(CarHidMessage::Report {
                component: 5,
                report: bytes::Bytes::from_static(&[0xCD]),
            })
        );
        assert_eq!(
            parse_hid(&Message::new(id::STOP_HID).u16(0, 5)),
            Some(CarHidMessage::Stop { component: 5 })
        );
        assert_eq!(parse_hid(&Message::new(id::START_HID).u16(0, 5)), None);
        assert_eq!(parse_hid(&Message::new(id::STOP_HID)), None);
    }

    #[test]
    fn alerting_is_ringing_when_incoming_and_connecting_when_outgoing() {
        assert_eq!(call_status_code(CallStatus::Alerting, true), 2);
        assert_eq!(call_status_code(CallStatus::Alerting, false), 3);
        assert_eq!(call_status_code(CallStatus::Incoming, true), 2);
        assert_eq!(call_status_code(CallStatus::Active, false), 4);
    }
}
