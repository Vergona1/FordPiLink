//! Control-session messages (spec 02 §3): TLV codec, typed readers, message
//! builders, reassembly across link packets and the message id catalogue.

use bytes::Bytes;

use crate::Iap2Error;

/// Start of every control message.
pub const MESSAGE_START: [u8; 2] = [0x40, 0x40];
/// Bytes before the parameters of a message.
pub const MESSAGE_HEADER_LEN: usize = 6;
/// Bytes before the data of a parameter.
pub const PARAM_HEADER_LEN: usize = 4;
/// Largest control message we keep while reassembling (the length field is
/// 16 bits, so this is also the protocol limit).
pub const MAX_MESSAGE_LEN: usize = u16::MAX as usize;

/// Message ids used by this crate (spec 02 Appendix A.1).
pub mod id {
    pub const START_BLUETOOTH_PAIRING: u16 = 0x0B00;
    pub const START_ROAD_OBJECT_DETECTION: u16 = 0x0D00;
    pub const START_DESTINATION_INFORMATION: u16 = 0x10DA;
    pub const START_IDENTIFICATION: u16 = 0x1D00;
    pub const IDENTIFICATION_INFORMATION: u16 = 0x1D01;
    pub const IDENTIFICATION_ACCEPTED: u16 = 0x1D02;
    pub const IDENTIFICATION_REJECTED: u16 = 0x1D03;
    pub const CANCEL_IDENTIFICATION: u16 = 0x1D05;
    pub const IDENTIFICATION_UPDATE: u16 = 0x1D06;
    pub const START_CALL_STATE_UPDATES: u16 = 0x4154;
    pub const CALL_STATE_UPDATE: u16 = 0x4155;
    pub const STOP_CALL_STATE_UPDATES: u16 = 0x4156;
    pub const START_COMMUNICATIONS_UPDATES: u16 = 0x4157;
    pub const COMMUNICATIONS_UPDATE: u16 = 0x4158;
    pub const STOP_COMMUNICATIONS_UPDATES: u16 = 0x4159;
    pub const START_LIST_UPDATES: u16 = 0x4170;
    pub const LIST_UPDATE: u16 = 0x4171;
    pub const STOP_LIST_UPDATES: u16 = 0x4172;
    pub const CARPLAY_AVAILABILITY: u16 = 0x4300;
    pub const CARPLAY_START_SESSION: u16 = 0x4301;
    pub const START_MEDIA_LIBRARY_INFORMATION: u16 = 0x4C00;
    pub const MEDIA_LIBRARY_INFORMATION: u16 = 0x4C01;
    pub const STOP_MEDIA_LIBRARY_INFORMATION: u16 = 0x4C02;
    pub const START_MEDIA_LIBRARY_UPDATES: u16 = 0x4C03;
    pub const MEDIA_LIBRARY_UPDATE: u16 = 0x4C04;
    pub const STOP_MEDIA_LIBRARY_UPDATES: u16 = 0x4C05;
    pub const BLUETOOTH_COMPONENT_INFORMATION: u16 = 0x4E01;
    pub const START_BLUETOOTH_CONNECTION_UPDATES: u16 = 0x4E03;
    pub const BLUETOOTH_CONNECTION_UPDATE: u16 = 0x4E04;
    pub const STOP_BLUETOOTH_CONNECTION_UPDATES: u16 = 0x4E05;
    pub const DEVICE_INFORMATION_UPDATE: u16 = 0x4E09;
    pub const DEVICE_LANGUAGE_UPDATE: u16 = 0x4E0A;
    pub const DEVICE_TIME_UPDATE: u16 = 0x4E0B;
    pub const DEVICE_UUID_UPDATE: u16 = 0x4E0C;
    pub const WIRELESS_CARPLAY_UPDATE: u16 = 0x4E0D;
    pub const DEVICE_TRANSPORT_IDENTIFIER: u16 = 0x4E0E;
    pub const START_NOW_PLAYING_UPDATES: u16 = 0x5000;
    pub const NOW_PLAYING_UPDATE: u16 = 0x5001;
    pub const STOP_NOW_PLAYING_UPDATES: u16 = 0x5002;
    pub const SET_NOW_PLAYING_INFORMATION: u16 = 0x5003;
    pub const START_ROUTE_GUIDANCE_UPDATES: u16 = 0x5200;
    pub const ROUTE_GUIDANCE_UPDATE: u16 = 0x5201;
    pub const ROUTE_GUIDANCE_MANEUVER: u16 = 0x5202;
    pub const STOP_ROUTE_GUIDANCE_UPDATES: u16 = 0x5203;
    pub const START_HID: u16 = 0x6800;
    pub const ACCESSORY_HID_REPORT: u16 = 0x6802;
    pub const STOP_HID: u16 = 0x6803;
    pub const REQUEST_WIFI_INFORMATION: u16 = 0x5700;
    pub const WIFI_INFORMATION: u16 = 0x5701;
    pub const START_VEHICLE_STATUS_UPDATES: u16 = 0xA100;
    pub const VEHICLE_STATUS_UPDATE: u16 = 0xA101;
    pub const STOP_VEHICLE_STATUS_UPDATES: u16 = 0xA102;
    pub const REQUEST_AUTHENTICATION_CERTIFICATE: u16 = 0xAA00;
    pub const AUTHENTICATION_CERTIFICATE: u16 = 0xAA01;
    pub const REQUEST_AUTHENTICATION_CHALLENGE_RESPONSE: u16 = 0xAA02;
    pub const AUTHENTICATION_RESPONSE: u16 = 0xAA03;
    pub const AUTHENTICATION_FAILED: u16 = 0xAA04;
    pub const AUTHENTICATION_SUCCEEDED: u16 = 0xAA05;
    pub const AUTHENTICATION_SERIAL_NUMBER: u16 = 0xAA06;
    pub const START_POWER_UPDATES: u16 = 0xAE00;
    pub const POWER_UPDATE: u16 = 0xAE01;
    pub const STOP_POWER_UPDATES: u16 = 0xAE02;
    pub const POWER_SOURCE_UPDATE: u16 = 0xAE03;
    pub const START_LOCATION_INFORMATION: u16 = 0xFFFA;
    pub const LOCATION_INFORMATION: u16 = 0xFFFB;
    pub const STOP_LOCATION_INFORMATION: u16 = 0xFFFC;
    pub const START_USB_DEVICE_MODE_AUDIO: u16 = 0xDA00;
    pub const USB_DEVICE_MODE_AUDIO_INFORMATION: u16 = 0xDA01;
    pub const START_USB_HOST_MODE: u16 = 0x7E00;
    pub const STOP_USB_HOST_MODE: u16 = 0x7E02;
    pub const INITIATE_CALL: u16 = 0x415A;
    pub const ACCEPT_CALL: u16 = 0x415B;
    pub const END_CALL: u16 = 0x415C;
    pub const SWAP_CALLS: u16 = 0x415D;
    pub const MERGE_CALLS: u16 = 0x415E;
    pub const HOLD_STATUS_UPDATE: u16 = 0x415F;
    pub const MUTE_STATUS_UPDATE: u16 = 0x4160;
    pub const SEND_DTMF: u16 = 0x4161;
    pub const EXTERNAL_ACCESSORY_START: u16 = 0xEA00;
    pub const REQUEST_APP_LAUNCH: u16 = 0xEA02;
}

/// Human name of a message id, for logs.
pub fn name(id: u16) -> &'static str {
    match id {
        0x1D00 => "StartIdentification",
        0x1D01 => "IdentificationInformation",
        0x1D02 => "IdentificationAccepted",
        0x1D03 => "IdentificationRejected",
        0x1D05 => "CancelIdentification",
        0x1D06 => "IdentificationInformationUpdate",
        0x4154 => "StartCallStateUpdates",
        0x4155 => "CallStateUpdate",
        0x4156 => "StopCallStateUpdates",
        0x4157 => "StartCommunicationsUpdates",
        0x4158 => "CommunicationsUpdate",
        0x4159 => "StopCommunicationsUpdates",
        0x415A => "InitiateCall",
        0x415B => "AcceptCall",
        0x415C => "EndCall",
        0x415D => "SwapCalls",
        0x415E => "MergeCalls",
        0x415F => "HoldStatusUpdate",
        0x4160 => "MuteStatusUpdate",
        0x4161 => "SendDTMF",
        0x4170 => "StartListUpdates",
        0x4171 => "ListUpdate",
        0x4172 => "StopListUpdates",
        0x4300 => "CarPlayAvailability",
        0x4301 => "CarPlayStartSession",
        0x4C00 => "StartMediaLibraryInformation",
        0x4C01 => "MediaLibraryInformation",
        0x4C02 => "StopMediaLibraryInformation",
        0x4C03 => "StartMediaLibraryUpdates",
        0x4C04 => "MediaLibraryUpdate",
        0x4C05 => "StopMediaLibraryUpdates",
        0x4E01 => "BluetoothComponentInformation",
        0x4E03 => "StartBluetoothConnectionUpdates",
        0x4E04 => "BluetoothConnectionUpdate",
        0x4E05 => "StopBluetoothConnectionUpdates",
        0x4E09 => "DeviceInformationUpdate",
        0x4E0A => "DeviceLanguageUpdate",
        0x4E0B => "DeviceTimeUpdate",
        0x4E0C => "DeviceUUIDUpdate",
        0x4E0D => "WirelessCarPlayUpdate",
        0x4E0E => "DeviceTransportIdentifierNotification",
        0x5000 => "StartNowPlayingUpdates",
        0x5001 => "NowPlayingUpdate",
        0x5002 => "StopNowPlayingUpdates",
        0x5003 => "SetNowPlayingInformation",
        0x5200 => "StartRouteGuidanceUpdates",
        0x5201 => "RouteGuidanceUpdate",
        0x5202 => "RouteGuidanceManeuverInformation",
        0x5203 => "StopRouteGuidanceUpdates",
        0x5700 => "RequestWiFiInformation",
        0x5701 => "WiFiInformation",
        0x6800 => "StartHID",
        0x6802 => "AccessoryHIDReport",
        0x6803 => "StopHID",
        0xA100 => "StartVehicleStatusUpdates",
        0xA101 => "VehicleStatusUpdate",
        0xA102 => "StopVehicleStatusUpdates",
        0xAA00 => "RequestAuthenticationCertificate",
        0xAA01 => "AuthenticationCertificate",
        0xAA02 => "RequestAuthenticationChallengeResponse",
        0xAA03 => "AuthenticationResponse",
        0xAA04 => "AuthenticationFailed",
        0xAA05 => "AuthenticationSucceeded",
        0xAA06 => "AccessoryAuthenticationSerialNumber",
        0xAA10..=0xAA15 => "DeviceAuthentication",
        0xAE00 => "StartPowerUpdates",
        0xAE01 => "PowerUpdate",
        0xAE02 => "StopPowerUpdates",
        0xAE03 => "PowerSourceUpdate",
        0xAE05 => "AccessoryPowerUpdate",
        0xFFFA => "StartLocationInformation",
        0xFFFB => "LocationInformation",
        0xFFFC => "StopLocationInformation",
        0xDA00 => "StartUSBDeviceModeAudio",
        0xDA01 => "USBDeviceModeAudioInformation",
        0x7E00 => "StartUSBHostMode",
        0x7E02 => "StopUSBHostMode",
        0xEA00 => "StartExternalAccessoryProtocolSession",
        0xEA02 => "RequestAppLaunch",
        0x0D01 => "RoadObjectDetectionUpdate",
        0x10DB => "DestinationInformation",
        _ => "unknown",
    }
}

/// One TLV parameter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Param {
    /// Parameter id, scoped to its message or group.
    pub id: u16,
    /// Raw data, without the 4-byte TLV header.
    pub data: Bytes,
}

impl Param {
    /// Zero-length data: the presence of the parameter means true.
    pub fn is_flag(&self) -> bool {
        self.data.is_empty()
    }

    /// One byte, `0` false and anything else true.
    pub fn as_bool(&self) -> Option<bool> {
        match self.data.as_ref() {
            [b] => Some(*b != 0),
            _ => None,
        }
    }

    /// One byte, unsigned.
    pub fn as_u8(&self) -> Option<u8> {
        match self.data.as_ref() {
            [b] => Some(*b),
            _ => None,
        }
    }

    /// Two bytes, big-endian.
    pub fn as_u16(&self) -> Option<u16> {
        <[u8; 2]>::try_from(self.data.as_ref())
            .ok()
            .map(u16::from_be_bytes)
    }

    /// Two bytes, big-endian, signed.
    pub fn as_i16(&self) -> Option<i16> {
        <[u8; 2]>::try_from(self.data.as_ref())
            .ok()
            .map(i16::from_be_bytes)
    }

    /// Four bytes, big-endian.
    pub fn as_u32(&self) -> Option<u32> {
        <[u8; 4]>::try_from(self.data.as_ref())
            .ok()
            .map(u32::from_be_bytes)
    }

    /// Eight bytes, big-endian.
    pub fn as_u64(&self) -> Option<u64> {
        <[u8; 8]>::try_from(self.data.as_ref())
            .ok()
            .map(u64::from_be_bytes)
    }

    /// UTF-8 with a terminating NUL. A missing NUL is tolerated; invalid
    /// UTF-8 is replaced, never rejected.
    pub fn as_text(&self) -> String {
        let bytes = self.data.as_ref();
        let bytes = bytes.strip_suffix(&[0]).unwrap_or(bytes);
        String::from_utf8_lossy(bytes).into_owned()
    }

    /// Packed array of big-endian `u16`s. A trailing odd byte is ignored.
    pub fn as_u16_list(&self) -> Vec<u16> {
        self.data
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_be_bytes([c[0], c[1]]))
            .collect()
    }

    /// The parameters nested in a group.
    pub fn group(&self) -> Vec<Param> {
        decode_params(&self.data).0
    }
}

impl Param {
    /// A parameter with raw data.
    pub fn raw(id: u16, data: &[u8]) -> Self {
        Self {
            id,
            data: Bytes::copy_from_slice(data),
        }
    }

    /// A parameter holding a NUL-terminated UTF-8 string.
    pub fn text(id: u16, value: &str) -> Self {
        let mut data = Vec::with_capacity(value.len() + 1);
        data.extend_from_slice(value.as_bytes());
        data.push(0);
        Self {
            id,
            data: Bytes::from(data),
        }
    }
}

/// Decodes a run of TLVs. Returns the parameters that decoded and `true`
/// when the whole run was clean. A broken TLV stops the run; the ones before
/// it are kept.
pub fn decode_params(mut data: &[u8]) -> (Vec<Param>, bool) {
    let mut out = Vec::new();
    while !data.is_empty() {
        if data.len() < PARAM_HEADER_LEN {
            return (out, false);
        }
        let len = usize::from(u16::from_be_bytes([data[0], data[1]]));
        if len < PARAM_HEADER_LEN || len > data.len() {
            return (out, false);
        }
        let id = u16::from_be_bytes([data[2], data[3]]);
        out.push(Param {
            id,
            data: Bytes::copy_from_slice(&data[PARAM_HEADER_LEN..len]),
        });
        data = &data[len..];
    }
    (out, true)
}

/// Encodes TLVs back to back (used for group data).
pub fn encode_params(params: &[Param]) -> Result<Bytes, Iap2Error> {
    let mut out = Vec::new();
    for p in params {
        append_tlv(&mut out, p.id, &p.data)?;
    }
    Ok(Bytes::from(out))
}

fn append_tlv(out: &mut Vec<u8>, id: u16, data: &[u8]) -> Result<(), Iap2Error> {
    let len = PARAM_HEADER_LEN + data.len();
    let len16 = u16::try_from(len).map_err(|_| Iap2Error::Protocol("parameter too long"))?;
    out.extend_from_slice(&len16.to_be_bytes());
    out.extend_from_slice(&id.to_be_bytes());
    out.extend_from_slice(data);
    Ok(())
}

/// A control message: id, parameters in wire order, and the bytes it came
/// from (or encodes to).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Message {
    /// Message id.
    pub id: u16,
    /// Parameters in wire order. Ids may repeat.
    pub params: Vec<Param>,
    /// Complete encoded message, header included.
    pub raw: Bytes,
}

impl Message {
    /// A message with no parameters yet.
    pub fn new(id: u16) -> Self {
        Self {
            id,
            params: Vec::new(),
            raw: Bytes::new(),
        }
    }

    /// Appends a parameter with raw data.
    #[must_use]
    pub fn with(mut self, id: u16, data: impl AsRef<[u8]>) -> Self {
        self.params.push(Param {
            id,
            data: Bytes::copy_from_slice(data.as_ref()),
        });
        self
    }

    /// Appends a zero-length (flag) parameter.
    #[must_use]
    pub fn flag(self, id: u16) -> Self {
        self.with(id, [])
    }

    /// Appends a `bool` parameter.
    #[must_use]
    pub fn bool(self, id: u16, value: bool) -> Self {
        self.with(id, [u8::from(value)])
    }

    /// Appends a `u8` parameter.
    #[must_use]
    pub fn u8(self, id: u16, value: u8) -> Self {
        self.with(id, [value])
    }

    /// Appends a `u16` parameter.
    #[must_use]
    pub fn u16(self, id: u16, value: u16) -> Self {
        self.with(id, value.to_be_bytes())
    }

    /// Appends a `u32` parameter.
    #[must_use]
    pub fn u32(self, id: u16, value: u32) -> Self {
        self.with(id, value.to_be_bytes())
    }

    /// Appends a `u64` parameter.
    #[must_use]
    pub fn u64(self, id: u16, value: u64) -> Self {
        self.with(id, value.to_be_bytes())
    }

    /// Appends a NUL-terminated UTF-8 string parameter.
    #[must_use]
    pub fn text(self, id: u16, value: &str) -> Self {
        let mut data = Vec::with_capacity(value.len() + 1);
        data.extend_from_slice(value.as_bytes());
        data.push(0);
        self.with(id, data)
    }

    /// Appends a packed `u16` array parameter.
    #[must_use]
    pub fn u16_list(self, id: u16, values: &[u16]) -> Self {
        let mut data = Vec::with_capacity(values.len() * 2);
        for v in values {
            data.extend_from_slice(&v.to_be_bytes());
        }
        self.with(id, data)
    }

    /// Appends a group parameter holding the given parameters.
    pub fn group(self, id: u16, members: &[Param]) -> Result<Self, Iap2Error> {
        let data = encode_params(members)?;
        Ok(self.with(id, data))
    }

    /// Encodes the message. Fails when it does not fit the 16-bit length.
    pub fn encode(&self) -> Result<Bytes, Iap2Error> {
        let mut body_len = MESSAGE_HEADER_LEN;
        for p in &self.params {
            body_len += PARAM_HEADER_LEN + p.data.len();
        }
        let total = u16::try_from(body_len).map_err(|_| Iap2Error::Protocol("message too long"))?;
        let mut out = Vec::with_capacity(body_len);
        out.extend_from_slice(&MESSAGE_START);
        out.extend_from_slice(&total.to_be_bytes());
        out.extend_from_slice(&self.id.to_be_bytes());
        for p in &self.params {
            append_tlv(&mut out, p.id, &p.data)?;
        }
        Ok(Bytes::from(out))
    }

    /// The first parameter with this id.
    pub fn param(&self, id: u16) -> Option<&Param> {
        self.params.iter().find(|p| p.id == id)
    }

    /// Every parameter with this id, in wire order.
    pub fn params_with(&self, id: u16) -> impl Iterator<Item = &Param> {
        self.params.iter().filter(move |p| p.id == id)
    }

    /// `true` when a parameter with this id is present.
    pub fn has(&self, id: u16) -> bool {
        self.param(id).is_some()
    }

    /// Text value of the first parameter with this id.
    pub fn text_value(&self, id: u16) -> Option<String> {
        self.param(id).map(Param::as_text)
    }

    /// Unsigned value of a `u8` parameter.
    pub fn u8_value(&self, id: u16) -> Option<u8> {
        self.param(id).and_then(Param::as_u8)
    }

    /// Unsigned value of a `u16` parameter.
    pub fn u16_value(&self, id: u16) -> Option<u16> {
        self.param(id).and_then(Param::as_u16)
    }

    /// Boolean value of a `bool` parameter.
    pub fn bool_value(&self, id: u16) -> Option<bool> {
        self.param(id).and_then(Param::as_bool)
    }

    /// Nested parameters of a group parameter.
    pub fn group_value(&self, id: u16) -> Option<Vec<Param>> {
        self.param(id).map(Param::group)
    }

    /// Parses one message from the front of `buf`. Returns the message and
    /// the number of bytes it occupies. The parameters are kept as far as
    /// they decode.
    pub fn decode(buf: &[u8]) -> Result<(Message, usize), MessageError> {
        if buf.len() >= 2 && buf[..2] != MESSAGE_START {
            return Err(MessageError::BadStart);
        }
        if buf.len() < MESSAGE_HEADER_LEN {
            return Err(MessageError::Short);
        }
        let len = usize::from(u16::from_be_bytes([buf[2], buf[3]]));
        if len < MESSAGE_HEADER_LEN {
            return Err(MessageError::BadLength);
        }
        if buf.len() < len {
            return Err(MessageError::Short);
        }
        let id = u16::from_be_bytes([buf[4], buf[5]]);
        let (params, _clean) = decode_params(&buf[MESSAGE_HEADER_LEN..len]);
        let msg = Message {
            id,
            params,
            raw: Bytes::copy_from_slice(&buf[..len]),
        };
        Ok((msg, len))
    }
}

/// Why a message could not be parsed from the front of a buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum MessageError {
    /// Fewer bytes than the message needs.
    #[error("message incomplete")]
    Short,
    /// The buffer does not start with `40 40`.
    #[error("message does not start with 40 40")]
    BadStart,
    /// The length field is smaller than the header.
    #[error("message length below header size")]
    BadLength,
}

/// Reassembles control messages from control-session payloads. A payload may
/// hold several messages, or a fragment of one.
#[derive(Debug, Default)]
pub struct ControlAssembler {
    buf: Vec<u8>,
    discarded: u64,
}

impl ControlAssembler {
    /// An empty assembler.
    pub fn new() -> Self {
        Self::default()
    }

    /// Bytes waiting for the rest of a message.
    pub fn pending(&self) -> usize {
        self.buf.len()
    }

    /// Bytes discarded because they did not start a message.
    pub const fn discarded(&self) -> u64 {
        self.discarded
    }

    /// Appends one control-session payload and appends every complete
    /// message to `out`.
    pub fn push(&mut self, payload: &[u8], out: &mut Vec<Message>) {
        self.buf.extend_from_slice(payload);
        loop {
            if self.buf.is_empty() {
                return;
            }
            match Message::decode(&self.buf) {
                Ok((msg, used)) => {
                    self.buf.drain(..used);
                    out.push(msg);
                }
                Err(MessageError::Short) => {
                    if self.buf.len() >= MAX_MESSAGE_LEN {
                        self.discard_all();
                    }
                    return;
                }
                Err(MessageError::BadStart | MessageError::BadLength) => {
                    self.discard_all();
                    return;
                }
            }
        }
    }

    fn discard_all(&mut self) {
        self.discarded += self.buf.len() as u64;
        self.buf.clear();
    }
}

/// Shorthand builders for the messages this crate sends.
pub mod build {
    use super::{Message, Param, id};

    /// `StartIdentification`, no parameters.
    pub fn start_identification() -> Message {
        Message::new(id::START_IDENTIFICATION)
    }

    /// `IdentificationAccepted`, no parameters.
    pub fn identification_accepted() -> Message {
        Message::new(id::IDENTIFICATION_ACCEPTED)
    }

    /// `IdentificationRejected` naming the rejected ids: the car's list of
    /// messages it sends (param 6) and of messages it accepts (param 7).
    pub fn identification_rejected(sent: &[u16], received: &[u16]) -> Message {
        let mut m = Message::new(id::IDENTIFICATION_REJECTED);
        m = m.u16_list(6, sent);
        if !received.is_empty() {
            m = m.u16_list(7, received);
        }
        m
    }

    /// `AuthenticationSucceeded`.
    pub fn authentication_succeeded() -> Message {
        Message::new(id::AUTHENTICATION_SUCCEEDED)
    }

    /// `RequestAuthenticationCertificate`.
    pub fn request_certificate() -> Message {
        Message::new(id::REQUEST_AUTHENTICATION_CERTIFICATE)
    }

    /// `RequestAuthenticationChallengeResponse` with the challenge in param 0.
    pub fn request_challenge(challenge: &[u8]) -> Message {
        Message::new(id::REQUEST_AUTHENTICATION_CHALLENGE_RESPONSE).with(0, challenge)
    }

    /// A parameter list for a group member.
    pub fn member(id: u16, data: &[u8]) -> Param {
        Param {
            id,
            data: bytes::Bytes::copy_from_slice(data),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(s: &str) -> Vec<u8> {
        s.split_whitespace()
            .map(|b| u8::from_str_radix(b, 16).unwrap())
            .collect()
    }

    #[test]
    fn spec_vector_identification_rejected_round_trip() {
        let bytes = hex("40 40 00 12 1D 03 00 06 00 06 43 01 00 06 00 07 43 00");
        let (msg, used) = Message::decode(&bytes).unwrap();
        assert_eq!(used, bytes.len());
        assert_eq!(msg.id, id::IDENTIFICATION_REJECTED);
        assert_eq!(msg.u16_list_of_param(6), vec![0x4301]);
        let rebuilt = build::identification_rejected(&[0x4301], &[0x4300]);
        assert_eq!(rebuilt.encode().unwrap().as_ref(), bytes.as_slice());
    }

    impl Message {
        fn u16_list_of_param(&self, id: u16) -> Vec<u16> {
            self.param(id).map(Param::as_u16_list).unwrap_or_default()
        }
    }

    #[test]
    fn spec_vector_device_language_update() {
        let bytes = hex("40 40 00 0D 4E 0A 00 07 00 00 65 6E 00");
        let msg = Message::new(id::DEVICE_LANGUAGE_UPDATE).text(0, "en");
        assert_eq!(msg.encode().unwrap().as_ref(), bytes.as_slice());
        let (back, _) = Message::decode(&bytes).unwrap();
        assert_eq!(back.text_value(0).as_deref(), Some("en"));
    }

    #[test]
    fn spec_vector_power_updates() {
        let max = hex("40 40 00 0C AE 01 00 06 00 00 03 E8");
        let will = hex("40 40 00 0B AE 01 00 05 00 01 01");
        assert_eq!(
            Message::new(id::POWER_UPDATE)
                .u16(0, 1000)
                .encode()
                .unwrap()
                .as_ref(),
            max.as_slice()
        );
        assert_eq!(
            Message::new(id::POWER_UPDATE)
                .bool(1, true)
                .encode()
                .unwrap()
                .as_ref(),
            will.as_slice()
        );
    }

    #[test]
    fn spec_vector_bluetooth_connection_update_and_availability() {
        let bt = hex("40 40 00 10 4E 04 00 06 00 00 00 01 00 04 00 01");
        let group_empty = Message::new(id::BLUETOOTH_CONNECTION_UPDATE)
            .u16(0, 1)
            .flag(1);
        assert_eq!(group_empty.encode().unwrap().as_ref(), bt.as_slice());

        let avail = hex("40 40 00 17 43 00 00 11 00 00 00 05 00 00 01 00 08 00 01 41 42 43 00");
        let wired = Message::new(id::CARPLAY_AVAILABILITY)
            .group(
                0,
                &[
                    Param {
                        id: 0,
                        data: bytes::Bytes::from_static(&[1]),
                    },
                    Param {
                        id: 1,
                        data: bytes::Bytes::from_static(b"ABC\0"),
                    },
                ],
            )
            .unwrap();
        assert_eq!(wired.encode().unwrap().as_ref(), avail.as_slice());
    }

    #[test]
    fn spec_vector_now_playing_reset_decodes() {
        let bytes =
            hex("40 40 00 19 50 01 00 13 00 01 00 05 00 00 00 00 05 00 07 00 00 05 00 10 00");
        let (msg, used) = Message::decode(&bytes).unwrap();
        assert_eq!(used, 25);
        assert_eq!(msg.id, id::NOW_PLAYING_UPDATE);
        let groups = msg.group_value(1).unwrap();
        assert_eq!(groups.len(), 3);
        assert_eq!(groups[0].id, 0);
        assert_eq!(groups[0].as_u8(), Some(0));
        assert_eq!(groups[2].id, 16);
    }

    #[test]
    fn reassembly_across_fragments_and_multiple_messages() {
        let a = Message::new(id::START_IDENTIFICATION).encode().unwrap();
        let b = Message::new(id::AUTHENTICATION_SUCCEEDED).encode().unwrap();
        let mut both = a.to_vec();
        both.extend_from_slice(&b);
        let mut asm = ControlAssembler::new();
        let mut out = Vec::new();
        asm.push(&both, &mut out);
        assert_eq!(out.len(), 2);
        assert_eq!(asm.pending(), 0);

        // One message split over two link payloads.
        let big = Message::new(id::AUTHENTICATION_CERTIFICATE)
            .with(0, vec![7u8; 300])
            .encode()
            .unwrap();
        let mut out = Vec::new();
        asm.push(&big[..100], &mut out);
        assert!(out.is_empty());
        asm.push(&big[100..], &mut out);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].param(0).unwrap().data.len(), 300);
    }

    #[test]
    fn reassembly_discards_garbage() {
        let mut asm = ControlAssembler::new();
        let mut out = Vec::new();
        asm.push(&[0x00, 0x01, 0x02], &mut out);
        assert!(out.is_empty());
        assert_eq!(asm.pending(), 0);
        assert_eq!(asm.discarded(), 3);
    }

    #[test]
    fn broken_parameter_keeps_earlier_ones() {
        // Message with a good param then a param whose length overruns.
        let bytes = hex("40 40 00 10 1D 01 00 05 00 00 41 00 09 00 01 00");
        let (msg, used) = Message::decode(&bytes).unwrap();
        assert_eq!(used, 0x10);
        assert_eq!(msg.params.len(), 1);
        assert_eq!(msg.text_value(0).as_deref(), Some("A"));
    }

    #[test]
    fn text_without_nul_is_tolerated() {
        let p = Param {
            id: 0,
            data: bytes::Bytes::from_static(b"Jag"),
        };
        assert_eq!(p.as_text(), "Jag");
    }

    #[test]
    fn name_lookup() {
        assert_eq!(name(0x4301), "CarPlayStartSession");
        assert_eq!(name(0x1234), "unknown");
    }
}
